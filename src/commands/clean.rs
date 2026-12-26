use crate::display_utils;
use crate::minion_registry::with_registry;
use crate::workspace;
use crate::worktree_scanner;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use tokio::io::AsyncBufReadExt;
use tokio::process::Command;

mod submodules;

/// Check if a file path represents an ephemeral file that's safe to discard
/// Ephemeral files include logs, build artifacts, IDE configs, etc.
fn is_ephemeral_file(path: &Path) -> bool {
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

    // Check for specific ephemeral files
    // Note: Cargo.lock is ephemeral for binary projects (auto-regenerated)
    // Note: events.jsonl and PR_DESCRIPTION.md live in the minion_dir in new
    // layouts (parent of checkout/), but we keep them here for legacy worktrees
    // where these files still live at the git worktree root.
    if matches!(
        file_name,
        "Cargo.lock" | ".DS_Store" | "Thumbs.db" | "events.jsonl" | "PR_DESCRIPTION.md"
    ) {
        return true;
    }

    // Check for log files
    if file_name.ends_with(".log") {
        return true;
    }

    // Check if any path component is an ephemeral directory
    // Use proper path component matching to avoid false positives
    // (e.g., "target_backup/" should not match "target/")
    for component in path.components() {
        if let std::path::Component::Normal(name) = component {
            if let Some(name_str) = name.to_str() {
                if matches!(
                    name_str,
                    "target"
                        | ".vscode"
                        | ".idea"
                        | ".vs"
                        | "node_modules"
                        | ".next"
                        | "dist"
                        | "build"
                        | ".cache"
                ) {
                    return true;
                }
            }
        }
    }

    false
}

/// Extract the minion ID from a directory name.
///
/// Directory names follow the branch convention `issue-<number>-<minion_id>`
/// (e.g., `issue-387-M0pf`). Uses `rfind("-M")` to locate the last `-M`
/// separator and returns everything after the hyphen. If no `-M` is found,
/// returns the full string as-is (preserving the previous behavior as a fallback).
fn extract_minion_id_from_dir(dir_name: &str) -> &str {
    if let Some(pos) = dir_name.rfind("-M") {
        &dir_name[pos + 1..]
    } else {
        dir_name
    }
}

/// Get the directory name that contains the minion ID, accounting for
/// new-style layouts where the checkout is at `minion_dir/checkout/`.
fn minion_dir_name(path: &Path) -> Option<&std::ffi::OsStr> {
    if path.file_name().map(|n| n == "checkout").unwrap_or(false) {
        path.parent().and_then(|p| p.file_name())
    } else {
        path.file_name()
    }
}

/// Minion ID for a discovered worktree, derived from its directory name.
///
/// Returns `None` unless the name parses as a minion ID (see
/// [`parse_minion_id`], e.g. `issue-42-M0pf` or `M0pf`). Non-standard dirs (e.g. a
/// prompt's PR-branch dir) have no directory-derived owner; their owners come
/// from the registry, and no lockfile is created for a non-minion name.
fn worktree_minion_id(wt: &worktree_scanner::Worktree) -> Option<String> {
    minion_id_from_path(&wt.path)
}

/// Minion ID parsed from a checkout or minion dir path (see [`worktree_minion_id`]).
fn minion_id_from_path(path: &Path) -> Option<String> {
    parse_minion_id(minion_dir_name(path)?.to_str()?)
}

/// Minion ID from a directory name like `issue-42-M0pf` or `M0pf`, if it has
/// that shape: `M` followed by 3 to 6 base36 digits, all lowercase (current
/// IDs) or all uppercase (legacy IDs). Generated IDs are zero-padded to three
/// digits, and six cover over two billion minions. This rejects most names
/// that merely start with `M` (`Microsoft`, `MyRepo`, `Mo`);
/// [`enclosing_minion_ids`] additionally never looks at owner/repo dirs.
fn parse_minion_id(name: &str) -> Option<String> {
    let id = extract_minion_id_from_dir(name);
    let digits = id.strip_prefix('M')?;
    let all = |f: fn(&char) -> bool| digits.chars().all(|c| c.is_ascii_digit() || f(&c));
    let looks_like_id = (3..=6).contains(&digits.len())
        && (all(char::is_ascii_lowercase) || all(char::is_ascii_uppercase));
    looks_like_id.then(|| id.to_string())
}

/// Minion IDs parsed from `path` and each of its ancestors below `work_dir`
/// (e.g. `M001` for `.../minion/issue-1-M001/notes`). A minion that holds its
/// lock but has no registry entry is only discoverable this way.
///
/// The repo components below `work_dir` are never minion dirs, so they are
/// skipped: an owner like `Mabc` must not get a lockfile. That is two
/// components for `work/<owner>/<repo>/...`, and one for ad-hoc prompt
/// workspaces (`work/ad-hoc/<minion_id>/...`).
fn enclosing_minion_ids(path: &Path, work_dir: &Path) -> Vec<String> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let repo_depth = match canonical
        .strip_prefix(work_dir)
        .ok()
        .and_then(|rel| rel.components().next())
    {
        Some(first) if first.as_os_str() == crate::commands::prompt::AD_HOC_REPO_DIR => 1,
        _ => 2,
    };
    let mut ids = Vec::new();
    for dir in canonical.ancestors().take_while(|a| {
        a.strip_prefix(work_dir)
            .is_ok_and(|rel| rel.components().count() > repo_depth)
    }) {
        let parsed = dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(parse_minion_id);
        if let Some(id) = parsed {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids
}

/// The minion dir (parent) of a new-style `minion_dir/checkout/` worktree, or
/// `None` for legacy layouts where the worktree is the minion dir itself.
fn minion_dir_of(wt: &worktree_scanner::Worktree) -> Option<&Path> {
    if wt
        .path
        .file_name()
        .map(|n| n == "checkout")
        .unwrap_or(false)
    {
        wt.path.parent()
    } else {
        None
    }
}

/// A Minion directory, but only if `gru clean` may delete that dir: it must be
/// strictly inside the workspace `work_dir`. A `checkout/` worktree elsewhere
/// (e.g. `/tmp/project/checkout`) has its parent left alone, so that parent's
/// other contents neither block cleanup nor get claimed.
fn deletable_minion_dir<'w>(minion_dir: Option<&'w Path>, work_dir: &Path) -> Option<&'w Path> {
    minion_dir.filter(|d| {
        d.canonicalize()
            .is_ok_and(|c| c.starts_with(work_dir) && c != work_dir)
    })
}

/// Returns `true` if the worktree's owning minion process holds its lockfile.
///
/// Checked independently of the registry, so a running minion is protected
/// even when its registry entry is missing, stale, or has no PID yet.
fn worktree_lock_held(wt: &worktree_scanner::Worktree, is_running: &dyn Fn(&str) -> bool) -> bool {
    worktree_minion_id(wt)
        .map(|id| is_running(&id))
        .unwrap_or(false)
}

/// Build a human-readable label like "M0pp (issue #393)" from a worktree.
fn worktree_label(wt: &worktree_scanner::Worktree) -> String {
    let lossy_name = minion_dir_name(&wt.path)
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".to_string());
    let minion_id = extract_minion_id_from_dir(&lossy_name);
    match wt.display_issue_number() {
        Some(num) => format!("{} (issue #{})", minion_id, num),
        None => minion_id.to_string(),
    }
}

/// The worktree's branch for display.
fn branch_label(wt: &worktree_scanner::Worktree) -> &str {
    if wt.branch.is_empty() {
        "none (HEAD is detached)"
    } else {
        &wt.branch
    }
}

/// Shorten a path by replacing the home directory prefix with `~`.
fn shorten_path(path: &Path) -> String {
    display_utils::shorten_path_home(path)
}

/// File-change summary from `git status --porcelain` output.
struct DirtySummary {
    modified: usize,
    untracked: usize,
}

impl std::fmt::Display for DirtySummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut parts = Vec::new();
        if self.modified > 0 {
            parts.push(format!("{} modified", self.modified));
        }
        if self.untracked > 0 {
            parts.push(format!("{} untracked", self.untracked));
        }
        if parts.is_empty() {
            write!(f, "no changes")
        } else {
            write!(f, "{}", parts.join(", "))
        }
    }
}

/// Returns `true` when `stderr` is the expected git message for fetching
/// into a branch that is checked out in a worktree (not a real error).
fn is_expected_fetch_refusal(stderr: &str) -> bool {
    stderr.contains("refusing to fetch into branch") && stderr.contains("checked out at")
}

/// Count modified and untracked files from `git status --porcelain` output.
fn count_dirty_files(porcelain_output: &str) -> DirtySummary {
    let mut modified = 0usize;
    let mut untracked = 0usize;
    for line in porcelain_output.lines() {
        if line.len() < 2 {
            continue;
        }
        let status = &line[..2];
        if status == "??" {
            untracked += 1;
        } else {
            modified += 1;
        }
    }
    DirtySummary {
        modified,
        untracked,
    }
}

/// Result of checking worktree file status.
struct WorktreeFileStatus {
    has_modified: bool,
    only_ephemeral: bool,
    /// Raw `git status --porcelain` output for file counting.
    porcelain: String,
}

impl WorktreeFileStatus {
    fn summary(&self) -> DirtySummary {
        count_dirty_files(&self.porcelain)
    }
}

/// Whether `dir` has a `.git` entry (file, dir, or symlink, even a dangling one).
///
/// Uses `symlink_metadata` rather than `exists()`, which follows symlinks and
/// would report a dangling `.git` symlink as "not a checkout". Treating it as a
/// checkout makes the git status check run and fail, which protects the dir.
fn has_git_entry(dir: &Path) -> bool {
    dir.join(".git").symlink_metadata().is_ok()
}

/// Check if worktree contains only ephemeral files
async fn check_worktree_files(worktree_path: &Path) -> Result<WorktreeFileStatus> {
    let output = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .arg("-C")
        .arg(worktree_path)
        .arg("status")
        .arg("--porcelain")
        // Override config that would hide changes: `status.showUntrackedFiles=no`
        // drops untracked files and `diff.ignoreSubmodules` hides submodule
        // edits, either of which would make a dirty checkout look clean. `all`
        // also lists files inside untracked dirs individually, so the ephemeral
        // check sees `newdir/main.rs` rather than just `newdir/`.
        .arg("--untracked-files=all")
        .arg("--ignore-submodules=none")
        .output()
        .await
        .context("Failed to check git status")?;

    if !output.status.success() {
        anyhow::bail!(
            "git status failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let lines: Vec<&str> = stdout.lines().collect();

    if lines.is_empty() {
        return Ok(WorktreeFileStatus {
            has_modified: false,
            only_ephemeral: true,
            porcelain: stdout,
        });
    }

    // Check if all modified/untracked files are ephemeral
    let mut has_important_files = false;

    for line in lines {
        // Parse git status --porcelain output
        // Format: XY filename
        // X = status in index, Y = status in working tree
        if line.len() < 3 {
            continue;
        }

        let mut file_path = &line[3..]; // Skip status characters and space

        // Handle quoted filenames (git porcelain format quotes special characters)
        // Example: ?? "file with spaces.txt"
        if file_path.starts_with('"') && file_path.ends_with('"') {
            file_path = &file_path[1..file_path.len() - 1];
        }

        // Handle renamed files (format: "old_name -> new_name")
        // For renames, we need to check both old and new names
        if let Some(arrow_pos) = file_path.find(" -> ") {
            let old_path = &file_path[..arrow_pos];
            let new_path = &file_path[arrow_pos + 4..];

            // Both old and new names must be ephemeral
            if !is_ephemeral_file(Path::new(old_path)) || !is_ephemeral_file(Path::new(new_path)) {
                has_important_files = true;
                break;
            }
            continue;
        }

        let path = Path::new(file_path);

        if !is_ephemeral_file(path) {
            has_important_files = true;
            break;
        }
    }

    Ok(WorktreeFileStatus {
        has_modified: true,
        only_ephemeral: !has_important_files,
        porcelain: stdout,
    })
}

/// Result of scanning worktrees for cleanup eligibility.
struct ScanResult {
    /// Worktrees eligible for removal, with their status reason.
    cleanable: Vec<(worktree_scanner::Worktree, worktree_scanner::WorktreeStatus)>,
    /// Worktrees skipped because they have active minion processes.
    skipped_active_minions: Vec<worktree_scanner::Worktree>,
    /// Worktrees skipped because they have open PRs.
    skipped_open_prs: Vec<worktree_scanner::Worktree>,
    /// Worktrees kept for the state of their checkout, with the reason (see
    /// [`check_checkout`]).
    kept: Vec<(worktree_scanner::Worktree, String)>,
    /// PRs (repo, number) that the registry has for the Minions of a checkout.
    minion_prs: HashMap<PathBuf, Vec<(String, String)>>,
    /// Registry entries for stopped minions with no corresponding git worktree.
    orphaned_minions: Vec<(String, PathBuf)>,
    /// Like those, but git does have a worktree there, of the given repository,
    /// which the scan didn't find. They are kept.
    unlisted_worktrees: Vec<(String, PathBuf, PathBuf)>,
    /// Bare repos with stale worktree references that need pruning.
    /// With the number of those references.
    stale_bare_repos: HashMap<PathBuf, usize>,
    /// Checkouts of minions that asked a question on their PR, which is over now.
    ended_pr_questions: HashSet<PathBuf>,
    /// IDs of minions that looked alive at scan time. Entries in `cleanable` may
    /// belong to these (e.g. PR merged while the PID looked alive); any other
    /// minion found alive at deletion time started after the scan.
    alive_ids: HashSet<String>,
}

/// Registry entries partitioned by liveness, keyed by canonical checkout path.
#[derive(Debug, Default)]
struct RegistryPartition {
    /// Checkouts of minions that look alive (lock held, PID alive, or running
    /// mode) or are waiting for an answer to a question.
    active: HashSet<PathBuf>,
    /// Subset of `active` whose liveness is confirmed by a held lockfile.
    locked: HashSet<PathBuf>,
    /// Checkout → (repo, PR number) of minions with an open question on their PR.
    /// Subset of `active` too: only the end of the PR makes them cleanable.
    pr_questions: HashMap<PathBuf, (String, String)>,
    /// Checkouts of minions that are not running.
    stopped: HashSet<PathBuf>,
    /// Stopped minions by ID, for orphan cleanup (registry entries with no git worktree).
    stopped_ids: Vec<(String, PathBuf)>,
    /// Adopted Minions' checkout path → (PR number, issue) (see `Worktree::pr_number`).
    adopted: HashMap<PathBuf, (String, Option<u64>)>,
    /// Checkout → (Minion ID, branch) of its Minions.
    branches: HashMap<PathBuf, Vec<(String, String)>>,
    /// Checkout → PRs (repo, number) of its Minions.
    minion_prs: HashMap<PathBuf, Vec<(String, String)>>,
    /// IDs of minions that looked alive at scan time.
    alive_ids: HashSet<String>,
    /// Their checkouts: `active` without the waiting ones.
    alive: HashSet<PathBuf>,
}

/// Whether a registry entry's process looks alive based on its PID and mode.
fn registry_pid_alive(info: &crate::minion_registry::MinionInfo) -> bool {
    match info.pid {
        // On non-Unix, is_process_alive always returns false, so we conservatively
        // assume a recorded PID is alive to avoid cleaning active worktrees.
        // On Unix, verify both PID existence and start time to detect reuse.
        Some(_) => cfg!(not(unix)) || info.is_running(),
        // No PID recorded: trust the mode field. Legacy entries (pre-PID) default
        // to Stopped, so they won't block cleanup. But if mode says the minion is
        // running, be conservative and protect the worktree.
        None => matches!(
            info.mode,
            crate::minion_registry::MinionMode::Autonomous
                | crate::minion_registry::MinionMode::Interactive
        ),
    }
}

/// Partition registry entries into active and stopped minion checkouts.
///
/// Active minions are protected from cleanup; stopped minions are cleanable as a
/// fallback even when git status checks (merged/closed/remote-deleted) find nothing.
/// `is_running` reports whether a minion's lockfile is held.
fn partition_registry(
    entries: Vec<(String, crate::minion_registry::MinionInfo)>,
    is_running: &dyn Fn(&str) -> bool,
) -> RegistryPartition {
    let mut part = RegistryPartition::default();
    for (minion_id, info) in entries {
        // A held lockfile is proof the minion's process is alive (the kernel
        // drops it on exit), so it overrides a stale or missing PID.
        let lock_held = is_running(&minion_id);
        let pid_alive = registry_pid_alive(&info);
        // Use checkout_path() (not worktree) because the scanner discovers
        // checkout paths from `git worktree list`. The registry stores the
        // minion_dir (parent of checkout/), so comparing raw worktree paths
        // would never match and active minions would not be protected.
        let checkout = info.checkout_path();
        let canonical = match checkout.canonicalize() {
            Ok(c) => c,
            Err(e) => {
                log::warn!(
                    "Warning: Failed to canonicalize checkout path for minion {}: {} (error: {})",
                    minion_id,
                    checkout.display(),
                    e
                );
                log::warn!(
                    "         Using original path, but this may cause comparison mismatches."
                );
                checkout
            }
        };

        part.branches
            .entry(canonical.clone())
            .or_default()
            .push((minion_id.clone(), info.branch.clone()));
        if let Some(pr) = &info.pr {
            part.minion_prs
                .entry(canonical.clone())
                .or_default()
                .push((info.repo.clone(), pr.clone()));
        }

        if info.command == crate::commands::fix::ADOPT_COMMAND {
            if let Some(pr) = &info.pr {
                part.adopted
                    .insert(canonical.clone(), (pr.clone(), info.issue));
            }
        }

        if let (Some(_), Some(pr)) = (&info.pr_question, &info.pr) {
            let pr = (info.repo.clone(), pr.clone());
            part.pr_questions.insert(canonical.clone(), pr);
        }

        if lock_held {
            part.locked.insert(canonical.clone());
        }
        if lock_held || pid_alive {
            part.alive_ids.insert(minion_id);
            part.alive.insert(canonical.clone());
            part.active.insert(canonical);
        } else if info.waits_for_answer() {
            // Its uncommitted work is needed once the question is answered.
            part.active.insert(canonical);
        } else {
            part.stopped.insert(canonical.clone());
            part.stopped_ids.push((minion_id, canonical));
        }
    }
    part
}

/// Whether a discovered worktree belongs to a minion whose lockfile is held.
///
/// A held lock means the process is definitely running, whether or not the
/// registry knows about it, so these worktrees are always protected.
fn is_lock_protected(
    wt: &worktree_scanner::Worktree,
    canonical_wt_path: &Path,
    locked: &HashSet<PathBuf>,
    is_running: &dyn Fn(&str) -> bool,
) -> bool {
    locked.contains(canonical_wt_path) || worktree_lock_held(wt, is_running)
}

/// The branch of a worktree with a detached `HEAD`, from the registry: that of
/// the Minion its directory is named after, or else of another one that uses it.
/// Empty if there is none.
fn registered_branch(
    wt: &worktree_scanner::Worktree,
    minions: Option<&Vec<(String, String)>>,
) -> String {
    let own_id = worktree_minion_id(wt);
    minions
        .into_iter()
        .flatten()
        .filter(|(_, branch)| !branch.is_empty())
        .min_by_key(|(id, _)| (Some(id) != own_id.as_ref(), id))
        .map(|(_, branch)| branch.clone())
        .unwrap_or_default()
}

/// `path` with its longest existing part canonicalized.
fn canonical_if_missing(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|dir| {
            let rest = path.strip_prefix(dir).ok()?;
            let dir = dir.canonicalize().ok()?;
            // Joining an empty path would add a slash.
            Some(if rest.as_os_str().is_empty() {
                dir
            } else {
                dir.join(rest)
            })
        })
        .unwrap_or_else(|| path.to_path_buf())
}

/// Why a worktree with a detached `HEAD` and no directory isn't pruned, and what
/// to do about it.
fn missing_detached_reason(bare_repo: &Path, path: &Path) -> String {
    let (repo, path) = (bare_repo.display(), path.display());
    format!(
        "HEAD is detached and the directory is missing, so pruning it may lose commits. If it \
         was deleted, run 'git -C {repo} worktree remove --force {path}'. If it was moved, run \
         'git -C {repo} worktree repair <new path>'"
    )
}

/// Discover worktrees, check their status, and categorize them for cleanup.
///
/// Detects stale worktree references, fetches bare repos, and uses the registry
/// for active/stopped minion detection. Without `force`, worktrees that fail
/// [`check_checkout`] are kept. Returns `None` if no worktrees exist.
async fn scan_worktrees(
    ws: &workspace::Workspace,
    base_branch: &str,
    force: bool,
) -> Result<Option<ScanResult>> {
    println!("Scanning for worktrees in {}...", ws.repos().display());

    // Discover all worktrees
    let worktrees = worktree_scanner::discover_worktrees(ws.repos())
        .await
        .context("Failed to discover worktrees")?;

    if worktrees.is_empty() {
        println!("No worktrees found.");
        return Ok(None);
    }

    println!("Found {} worktrees. Checking status...\n", worktrees.len());

    // Load registry and get active minion worktrees
    // Note: There's a narrow race condition where a minion could start between registry load
    // and worktree checks. remove_worktrees re-checks each minion's lock before deleting.
    let RegistryPartition {
        active: active_minion_worktrees,
        locked: locked_minion_worktrees,
        stopped: stopped_minion_worktrees,
        stopped_ids: stopped_minion_ids,
        adopted: adopted_prs,
        branches,
        minion_prs,
        alive_ids,
        pr_questions,
        alive: registry_alive,
    } = with_registry(|registry| {
        Ok(partition_registry(
            registry.list(),
            &crate::minion_lock::is_held,
        ))
    })
    .await
    .context(
        "Failed to load minion registry from the default location. This may be due to a missing \
         or corrupt registry file, or insufficient file permissions. The default registry is \
         typically located at ~/.gru/state/minions.json.",
    )?;

    // Detect stale worktree references (directory no longer exists on disk)
    let (stale, mut worktrees): (Vec<_>, Vec<_>) =
        worktrees.into_iter().partition(|wt| !wt.path.exists());

    for wt in &mut worktrees {
        let canonical = wt.path.canonicalize().unwrap_or_else(|_| wt.path.clone());
        if let Some((pr, issue)) = adopted_prs.get(&canonical) {
            wt.pr_number = Some(pr.clone());
            wt.registry_issue = *issue;
        }
        if wt.branch.is_empty() {
            wt.branch = registered_branch(wt, branches.get(&canonical));
        }
    }

    // Pruning drops git's last reference to commits made on a detached HEAD, and
    // the state of a rebase. The directory may only have been moved. git prunes
    // whole repositories, so the other entries of that one stay too.
    let detached_repos: HashSet<PathBuf> = stale
        .iter()
        .filter(|wt| !force && wt.branch.is_empty())
        .map(|wt| wt.bare_repo_path.clone())
        .collect();
    let (stale_kept, stale): (Vec<_>, Vec<_>) = stale
        .into_iter()
        .partition(|wt| detached_repos.contains(&wt.bare_repo_path));
    let (stale_kept, held_back): (Vec<_>, Vec<_>) =
        stale_kept.into_iter().partition(|wt| wt.branch.is_empty());
    for wt in &held_back {
        println!(
            "Stale worktree reference: {} (directory missing; not pruned, because the same \
             repository has one with a detached HEAD, see below)",
            wt.path.display()
        );
    }
    if !held_back.is_empty() {
        println!();
    }
    // Without `checkout/`, a registry entry's checkout path is its Minion directory.
    let kept_dirs: HashSet<PathBuf> = stale_kept
        .iter()
        .flat_map(|wt| [Some(wt.path.as_path()), minion_dir_of(wt)])
        .flatten()
        .map(canonical_if_missing)
        .collect();
    let mut kept: Vec<_> = stale_kept
        .into_iter()
        .map(|wt| {
            let reason = missing_detached_reason(&wt.bare_repo_path, &wt.path);
            (wt, reason)
        })
        .collect();

    let mut stale_bare_repos = HashMap::new();
    if !stale.is_empty() {
        for wt in &stale {
            println!(
                "Stale worktree reference: {} (directory missing)",
                wt.path.display()
            );
            *stale_bare_repos
                .entry(wt.bare_repo_path.clone())
                .or_default() += 1;
        }
        println!(
            "Found {} stale worktree reference(s) to prune.\n",
            stale.len()
        );
    }

    // Build set of discovered worktree paths for orphan detection later.
    // Use fallback-to-original on canonicalize failure for consistent path comparison.
    let discovered_paths: HashSet<_> = worktrees
        .iter()
        .map(|wt| wt.path.canonicalize().unwrap_or_else(|_| wt.path.clone()))
        .collect();

    // Fetch once per bare repo so that local refs (e.g. `main`) are current.
    // check_merged() runs `git branch --merged <base_branch>` against local refs,
    // so without a fetch it may miss recently-merged branches.
    // check_remote_deleted() uses git ls-remote (a live query) so doesn't need this.
    // If fetch fails, subsequent checks proceed with potentially stale refs — this is
    // intentionally conservative (no worktrees are incorrectly cleaned).
    let bare_repos: HashSet<_> = worktrees
        .iter()
        .map(|wt| wt.bare_repo_path.clone())
        .collect();
    for bare_repo in &bare_repos {
        let fetch_output = Command::new("git")
            .arg("-C")
            .arg(bare_repo)
            .args(["fetch", "--prune"])
            .output()
            .await;

        match fetch_output {
            Ok(result) if !result.status.success() => {
                let stderr = String::from_utf8_lossy(&result.stderr);
                // Git refuses to fetch into a ref checked out in a worktree, producing
                // "fatal: refusing to fetch into branch '...' checked out at '...'".
                // This is expected for active worktrees and not an error.
                if !is_expected_fetch_refusal(&stderr) {
                    log::warn!(
                        "Failed to fetch for {}: {}",
                        bare_repo.display(),
                        stderr.trim()
                    );
                }
            }
            Err(e) => {
                log::warn!("Failed to run git fetch for {}: {}", bare_repo.display(), e);
            }
            _ => {}
        }
    }

    // Check status of each worktree
    let mut cleanable = Vec::new();
    let mut skipped_active_minions = Vec::new();
    let mut skipped_open_prs = Vec::new();
    let mut ended_pr_questions = HashSet::new();
    for wt in worktrees {
        // Skip if this worktree has an active minion
        // Canonicalize the worktree path for reliable comparison
        let canonical_wt_path = match wt.path.canonicalize() {
            Ok(canonical) => canonical,
            Err(e) => {
                log::warn!(
                    "Warning: Failed to canonicalize worktree path: {} (error: {})",
                    wt.path.display(),
                    e
                );
                log::warn!("         Using original path for comparison.");
                wt.path.clone()
            }
        };

        if is_lock_protected(
            &wt,
            &canonical_wt_path,
            &locked_minion_worktrees,
            &crate::minion_lock::is_held,
        ) {
            skipped_active_minions.push(wt);
            continue;
        }

        let mut is_active_minion = active_minion_worktrees.contains(&canonical_wt_path);
        if let Some((repo, pr)) = pr_questions.get(&canonical_wt_path) {
            // The work goes on after the answer as long as the PR is open, even
            // if the issue is closed.
            if pr_is_open(&wt.host, repo, pr).await {
                skipped_active_minions.push(wt);
                continue;
            }
            is_active_minion &= registry_alive.contains(&canonical_wt_path);
            ended_pr_questions.insert(canonical_wt_path.clone());
        }

        let status = if is_active_minion {
            // Active minion worktree by PID only — PID detection is unreliable (PID
            // reuse). Check GitHub-derived terminal states as a fallback. We
            // intentionally skip the git-level check_merged() here because a
            // newly-created branch identical to base would be a false positive for
            // an active minion, and skip check_remote_deleted() because a running
            // minion's branch is usually not pushed yet (issue #957).
            if wt.check_pr_merged_on_github().await.unwrap_or(false) {
                worktree_scanner::WorktreeStatus::PrMerged
            } else if matches!(wt.check_issue_closed().await.unwrap_or(None), Some(true)) {
                worktree_scanner::WorktreeStatus::IssueClosed
            } else {
                skipped_active_minions.push(wt);
                continue;
            }
        } else {
            let status = wt
                .status(base_branch)
                .await
                .with_context(|| format!("Failed to check status of {}", wt.path.display()))?;
            if status != worktree_scanner::WorktreeStatus::Active {
                status
            } else if stopped_minion_worktrees.contains(&canonical_wt_path)
                || ended_pr_questions.contains(&canonical_wt_path)
            {
                // Git status says "active" but the minion process is stopped.
                worktree_scanner::WorktreeStatus::MinionStopped
            } else {
                continue;
            }
        };

        let prs = minion_prs
            .get(&canonical_wt_path)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let stopped = status == worktree_scanner::WorktreeStatus::MinionStopped;
        if !force {
            // Whether a stopped Minion's PR is open is checked below, for `force` too.
            let lookup = (!stopped).then_some(github_has_open_pr as PrOpenFn);
            let checked = check_checkout(&wt, &status, false, prs, &github_pr_heads, lookup).await;
            if let Err(reason) = checked {
                kept.push((wt, reason));
                continue;
            }
        }
        // With --force, a worktree for which no PR can be looked up may go.
        if stopped && wt.can_look_up_prs(prs) {
            let has_open_pr = wt.has_open_pr(prs).await.unwrap_or_else(|e| {
                log::warn!("Failed to check for open PRs: {:#}", e);
                // Conservative default: assume an open PR exists so we don't
                // accidentally clean a worktree under review.
                true
            });
            if has_open_pr {
                skipped_open_prs.push(wt);
                continue;
            }
        }
        cleanable.push((wt, status));
    }

    // Find orphaned registry entries (stopped minions not discovered as git worktrees)
    // These are entries like ad-hoc prompts that have a work directory but no bare repo.
    let work_dir = canonical_work_dir(ws);
    let mut orphaned_minions = Vec::new();
    let mut unlisted_worktrees = Vec::new();
    for (id, path) in stopped_minion_ids {
        if discovered_paths.contains(&path) || kept_dirs.contains(&canonical_if_missing(&path)) {
            continue;
        }
        // Of other directories, only the registry entry is removed.
        if let OrphanDirAction::Remove(dir) = classify_orphan_path(&path, &work_dir) {
            if let Ok(Some(repo)) = linked_worktree_repo(&dir).await {
                unlisted_worktrees.push((id, path, repo));
                continue;
            }
        }
        orphaned_minions.push((id, path));
    }
    // Note: stopped_minion_ids only holds entries whose lock was not held at scan
    // time; clean_orphans takes the lock before deleting anything.

    Ok(Some(ScanResult {
        cleanable,
        skipped_active_minions,
        skipped_open_prs,
        kept,
        minion_prs,
        orphaned_minions,
        unlisted_worktrees,
        stale_bare_repos,
        ended_pr_questions,
        alive_ids,
    }))
}

/// Whether a PR is open. If GitHub can't tell, it may be.
async fn pr_is_open(host: &str, repo: &str, pr: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return true;
    };
    crate::pr_monitor::get_pr_info_for_exit_notification(host, owner, name, pr)
        .await
        .unwrap_or_else(|e| {
            log::warn!("Failed to check PR #{pr} of {repo}: {e:#}");
            true
        })
}

/// Describes the work in a cleanable checkout, to tell the user what will happen.
async fn checkout_status(checkout: &Path) -> String {
    let Ok(files) = check_worktree_files(checkout).await else {
        return "unknown (unable to check)".to_string();
    };
    if files.has_modified && !files.only_ephemeral {
        return format!("dirty ({} - requires --force)", files.summary());
    }
    if let Err(reason) = submodules::check(checkout).await {
        return format!("{reason:#} (requires --force)");
    }
    if files.has_modified {
        "dirty (ephemeral files only - will auto-force)".to_string()
    } else {
        "clean".to_string()
    }
}

/// Display the scan results: skipped worktrees, cleanable worktrees, and orphaned entries.
///
/// Returns `false` if there is nothing to clean (early exit).
async fn display_scan_results(ws: &workspace::Workspace, scan: &ScanResult) -> bool {
    // Display skipped worktrees with active minions
    if !scan.skipped_active_minions.is_empty() {
        println!(
            "Skipped {} worktree(s) with active or waiting minions:\n",
            scan.skipped_active_minions.len()
        );
        for wt in &scan.skipped_active_minions {
            println!("  {} (active or waiting minion)", worktree_label(wt));
            println!("    Branch: {}", branch_label(wt));
            println!("    Repo: {}", wt.repo);
            println!();
        }
    }

    // Display skipped worktrees with open PRs
    if !scan.skipped_open_prs.is_empty() {
        println!(
            "Skipped {} worktree(s) with open PRs:\n",
            scan.skipped_open_prs.len()
        );
        for wt in &scan.skipped_open_prs {
            println!("  {} (open PR)", worktree_label(wt));
            println!("    Branch: {}", branch_label(wt));
            println!("    Repo: {}", wt.repo);
            println!();
        }
    }

    // Display worktrees kept for the state of their checkout
    if !scan.kept.is_empty() {
        println!(
            "Kept {} worktree(s) (--force removes them, unless both their PR and issue are open):\n",
            scan.kept.len()
        );
        for (wt, reason) in &scan.kept {
            println!("  {} ({})", worktree_label(wt), reason);
            println!("    Branch: {}", branch_label(wt));
            println!("    Repo: {}", wt.repo);
            println!();
        }
    }

    if !scan.unlisted_worktrees.is_empty() {
        println!("Kept worktrees that the scan couldn't check:\n");
        for (minion_id, path, repo) in &scan.unlisted_worktrees {
            println!("  {} ({})", minion_id, linked_reason(repo));
            println!("    Path: {}", path.display());
            println!("    To remove it yourself, use 'git worktree remove'");
            println!();
        }
    }

    if scan.cleanable.is_empty() && scan.orphaned_minions.is_empty() {
        let has_skips = !scan.skipped_active_minions.is_empty()
            || !scan.skipped_open_prs.is_empty()
            || !scan.kept.is_empty()
            || !scan.unlisted_worktrees.is_empty();
        if !has_skips {
            println!("No worktrees to clean.");
        } else {
            println!("No cleanable worktrees found (see above why the others stay).");
        }
        return false;
    }

    // Display cleanable worktrees
    if !scan.cleanable.is_empty() {
        println!("Cleanable worktrees:\n");
        for (wt, status) in &scan.cleanable {
            let reason = match status {
                worktree_scanner::WorktreeStatus::Merged => "no unmerged commits",
                worktree_scanner::WorktreeStatus::PrMerged => "PR merged",
                worktree_scanner::WorktreeStatus::IssueClosed => "issue closed",
                worktree_scanner::WorktreeStatus::RemoteDeleted => "remote deleted",
                worktree_scanner::WorktreeStatus::MinionStopped => "minion stopped",
                worktree_scanner::WorktreeStatus::Active => {
                    unreachable!("Active worktree should not be in cleanable list")
                }
            };
            println!("  {} ({})", worktree_label(wt), reason);
            println!("    Branch: {}", branch_label(wt));
            println!("    Repo: {}", wt.repo);

            println!("    Status: {}", checkout_status(&wt.path).await);
            println!();
        }
    }

    // Display orphaned registry entries
    if !scan.orphaned_minions.is_empty() {
        println!("Orphaned registry entries:\n");
        let work_dir = canonical_work_dir(ws);
        for (minion_id, path) in &scan.orphaned_minions {
            println!("  {} (minion stopped, no git worktree)", minion_id);
            println!("    Path: {}", path.display());
            if let Some(reason) = classify_orphan_path(path, &work_dir).kept_reason() {
                println!(
                    "    Registry entry only; {} and will be left in place",
                    reason
                );
            }
            println!();
        }
    }

    true
}

/// What to do with the directory of an orphaned registry entry.
#[derive(Debug)]
enum OrphanDirAction {
    /// Directory doesn't exist; only the registry entry needs removing.
    Missing,
    /// Directory is inside the workspace; remove it (canonical path).
    Remove(PathBuf),
    /// Directory is outside the workspace; leave it, remove only the registry entry.
    OutsideWorkspace,
    /// Path is the work dir itself; never remove it, remove only the registry entry.
    WorkDirItself,
    /// Path is a subdirectory of a git checkout (e.g. `gru prompt --worktree
    /// <checkout>/src`); never remove part of a checkout, drop only the entry.
    InsideCheckout,
    /// Path exists but couldn't be canonicalized; skip the entry entirely.
    CanonicalizeFailed(std::io::Error),
}

impl OrphanDirAction {
    /// Why the directory is kept while the registry entry is removed, if it is.
    fn kept_reason(&self) -> Option<&'static str> {
        match self {
            Self::OutsideWorkspace => Some("directory is outside workspace"),
            Self::WorkDirItself => Some("path is the workspace work dir"),
            Self::InsideCheckout => Some("directory is inside a git checkout"),
            _ => None,
        }
    }
}

/// Canonical form of the workspace work dir, falling back to the raw path.
fn canonical_work_dir(ws: &workspace::Workspace) -> PathBuf {
    ws.work()
        .canonicalize()
        .unwrap_or_else(|_| ws.work().to_path_buf())
}

/// Decide how to handle an orphaned entry's directory.
///
/// Safety: only directories inside `work_dir` are ever removed, guarding against
/// corrupt or hand-edited registry entries. The path is canonicalized to prevent
/// traversal (e.g. "work/../../etc"). `work_dir` should already be canonical.
fn classify_orphan_path(path: &Path, work_dir: &Path) -> OrphanDirAction {
    if !path.exists() {
        return OrphanDirAction::Missing;
    }
    match path.canonicalize() {
        // Never remove the work dir itself, only directories beneath it.
        Ok(p) if p == work_dir => OrphanDirAction::WorkDirItself,
        Ok(p) if p.starts_with(work_dir) => {
            // Look for an enclosing git checkout between the path and work_dir.
            let inside_checkout = p
                .ancestors()
                .skip(1)
                .take_while(|a| *a != work_dir && a.starts_with(work_dir))
                .any(has_git_entry);
            if inside_checkout {
                OrphanDirAction::InsideCheckout
            } else {
                OrphanDirAction::Remove(p)
            }
        }
        Ok(_) => OrphanDirAction::OutsideWorkspace,
        Err(e) => OrphanDirAction::CanonicalizeFailed(e),
    }
}

/// Prompt the user for confirmation before removing worktrees.
///
/// Returns `true` if the user confirms (or if `force` is set), `false` if cancelled.
async fn confirm_removal(total_cleanable: usize, force: bool) -> Result<bool> {
    if !force {
        print!("Remove {} item(s)? [y/N]: ", total_cleanable);
        std::io::stdout().flush()?;

        let mut input = String::new();
        let stdin = tokio::io::stdin();
        let mut reader = tokio::io::BufReader::new(stdin);
        reader.read_line(&mut input).await?;
        let input = input.trim().to_lowercase();

        if input != "y" && input != "yes" {
            println!("Cancelled.");
            return Ok(false);
        }
    }

    Ok(true)
}

/// Resolve the current tip of `branch` in the bare repo: `Ok(None)` if the
/// branch does not exist, `Err` if git cannot say.
async fn resolve_branch_tip(bare_repo: &Path, branch: &str) -> Result<Option<String>> {
    let full_ref = format!("refs/heads/{}", branch);
    let out = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .arg("-C")
        .arg(bare_repo)
        .args(["rev-parse", "--verify", "--quiet", &full_ref])
        .output()
        .await
        .context("failed to run `git rev-parse`")?;
    match out.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        )),
        // `--verify --quiet` exits 1 with no output when the ref is absent.
        Some(1) if out.stderr.is_empty() => Ok(None),
        _ => anyhow::bail!(
            "`git rev-parse` failed for {}: {}",
            full_ref,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// A git command in its own process group, so that Ctrl-C in the terminal doesn't
/// stop it between two steps that belong together.
fn bare_git(bare_repo: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .arg("-C")
        .arg(bare_repo)
        .args(args);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

/// Fail unless every local and remote-tracking ref points at an existing
/// object. `for-each-ref --contains` silently skips a ref whose object is
/// missing, which would hide a ref that might have been the one preserving the
/// tip.
async fn ensure_refs_resolvable(bare_repo: &Path) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let list = bare_git(
        bare_repo,
        &[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/heads",
            "refs/remotes",
        ],
    )
    .output()
    .await
    .context("failed to run `git for-each-ref`")?;
    if !list.status.success() {
        anyhow::bail!(
            "`git for-each-ref` failed: {}",
            String::from_utf8_lossy(&list.stderr).trim()
        );
    }
    let mut child = bare_git(bare_repo, &["cat-file", "--batch-check"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("failed to run `git cat-file`")?;
    let mut stdin = child.stdin.take().context("no stdin for `git cat-file`")?;
    let input = list.stdout;
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
    });
    let out = child
        .wait_with_output()
        .await
        .context("failed to wait for `git cat-file`")?;
    let _ = writer.await;
    if !out.status.success() {
        anyhow::bail!(
            "`git cat-file` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    if let Some(line) = String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|l| l.ends_with(" missing"))
    {
        anyhow::bail!("a ref points at a missing object ({})", line);
    }
    Ok(())
}

/// Whether some other ref (local branch or remote-tracking ref) contains `tip`.
///
/// `branch`'s own ref never counts. With `ignore_own_remote_ref`, neither does
/// `refs/remotes/origin/<branch>` (known stale: origin lacks the branch) or any
/// symbolic ref aliasing it (e.g. `origin/HEAD`). Errors propagate: callers
/// must not treat "could not tell" as "preserved".
async fn other_ref_holds_tip(
    bare_repo: &Path,
    branch: &str,
    tip: &str,
    ignore_own_remote_ref: bool,
) -> Result<bool> {
    ensure_refs_resolvable(bare_repo).await?;
    let own_branch = format!("refs/heads/{}", branch);
    let own_tracking = format!("refs/remotes/origin/{}", branch);
    let out = bare_git(
        bare_repo,
        &[
            "for-each-ref",
            "--contains",
            tip,
            "--format=%(refname)%09%(symref)",
            "refs/heads",
            "refs/remotes",
        ],
    )
    .output()
    .await
    .context("failed to run `git for-each-ref`")?;
    if !out.status.success() {
        anyhow::bail!(
            "`git for-each-ref` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().any(|line| {
        let (name, symref) = line.split_once('\t').unwrap_or((line, ""));
        name != own_branch
            && !(ignore_own_remote_ref && (name == own_tracking || symref == own_tracking))
    }))
}

/// Whether another worktree of the bare repo still has `branch` checked out.
async fn branch_checked_out_elsewhere(bare_repo: &Path, branch: &str) -> Result<bool> {
    let out = bare_git(bare_repo, &["worktree", "list", "--porcelain"])
        .output()
        .await
        .context("failed to run `git worktree list`")?;
    if !out.status.success() {
        anyhow::bail!(
            "`git worktree list` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let want = format!("branch refs/heads/{}", branch);
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l == want))
}

/// Delete `branch` only if it still points at `tip` (the commit that was
/// checked), so a commit made after the check is never dropped, and only if no
/// other worktree has it checked out. When the check relied on other refs
/// holding the tip (`needs_ref_proof`), re-verify after deleting that one still
/// does (a force-fetch may have moved it) and restore the branch if not; an
/// error while verifying counts as failed proof. Returns whether the branch was
/// deleted.
async fn delete_branch_if_unchanged(
    bare_repo: &Path,
    branch: &str,
    tip: &str,
    needs_ref_proof: bool,
    ignore_own_remote_ref: bool,
) -> Result<bool> {
    // `update-ref -d` lacks the checked-out-branch protection of `branch -D`.
    if branch_checked_out_elsewhere(bare_repo, branch).await? {
        log::warn!(
            "  Warning: kept branch {}: another worktree has it checked out",
            branch
        );
        return Ok(false);
    }
    let full_ref = format!("refs/heads/{}", branch);
    let del = bare_git(bare_repo, &["update-ref", "-d", &full_ref, tip])
        .output()
        .await
        .context("failed to run `git update-ref -d`")?;
    if !del.status.success() {
        log::warn!(
            "  Warning: kept branch {}: it changed since it was checked ({})",
            branch,
            String::from_utf8_lossy(&del.stderr).trim()
        );
        return Ok(false);
    }
    if needs_ref_proof {
        let still_held = other_ref_holds_tip(bare_repo, branch, tip, ignore_own_remote_ref)
            .await
            .unwrap_or(false);
        if !still_held {
            // The ref that preserved the tip moved or vanished (or we could not
            // tell). Put the branch back.
            let restored = bare_git(bare_repo, &["update-ref", &full_ref, tip, ""])
                .output()
                .await
                .map(|o| o.status.success())
                .unwrap_or(false);
            if restored {
                log::warn!(
                    "  Warning: kept branch {}: its only other reference changed during cleanup",
                    branch
                );
            } else {
                // Never overwrite a branch someone recreated meanwhile: the
                // empty old value makes `update-ref` create the ref only if absent.
                log::error!(
                    "  Could not restore branch {} after cleanup; recover its commits with: git -C {} update-ref refs/gru/recovered/{}/{} {} ''",
                    branch,
                    bare_repo.display(),
                    branch,
                    &tip[..tip.len().min(12)],
                    tip
                );
            }
            return Ok(false);
        }
    }
    // Best effort: what `git branch -D` also removes.
    let _ = bare_git(
        bare_repo,
        &["config", "--remove-section", &format!("branch.{}", branch)],
    )
    .output()
    .await;
    Ok(true)
}

/// Whether `branch` (currently at `tip`) has commits that no other local
/// branch or remote ref contains, i.e. work that deleting it would make
/// unreachable.
///
/// If git cannot answer (e.g. an unrelated broken ref), returns `Err` so the
/// caller keeps the entry instead of deleting it.
///
/// With `ignore_own_remote_ref`, `refs/remotes/origin/<branch>` and symbolic
/// aliases to it are not evidence: the caller knows origin no longer has the
/// branch, so such a ref is stale and the next prune would drop the last
/// reference to its commits.
async fn has_unpreserved_commits(
    bare_repo: &Path,
    branch: &str,
    tip: &str,
    ignore_own_remote_ref: bool,
) -> Result<bool> {
    Ok(!other_ref_holds_tip(bare_repo, branch, tip, ignore_own_remote_ref).await?)
}

/// Looks up the head SHAs of a worktree's merged PRs (injectable for tests).
type PrHeadsFn<'a> = &'a (dyn Fn(
    &worktree_scanner::Worktree,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<String>>> + Send>>
         + Sync);

/// Production [`PrHeadsFn`]: asks GitHub.
fn github_pr_heads(
    wt: &worktree_scanner::Worktree,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<String>>> + Send>> {
    let wt = wt.clone();
    Box::pin(async move { wt.merged_pr_head_oids().await })
}

/// Looks up whether a worktree's branch, or one of the given PRs, has an open PR
/// (injectable for tests).
type PrOpenFn = fn(
    &worktree_scanner::Worktree,
    &[(String, String)],
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool>> + Send>>;

/// Production [`PrOpenFn`]: asks GitHub.
fn github_has_open_pr(
    wt: &worktree_scanner::Worktree,
    minion_prs: &[(String, String)],
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool>> + Send>> {
    let (wt, minion_prs) = (wt.clone(), minion_prs.to_vec());
    Box::pin(async move { wt.has_open_pr(&minion_prs).await })
}

/// Whether the current local tip of `wt`'s branch is covered by a merged PR
/// head: equal to it, or an ancestor of it. Squash merges leave no trace in the
/// base branch, so this is what proves the branch holds nothing unmerged.
async fn tip_covered_by_merged_pr(
    wt: &worktree_scanner::Worktree,
    tip: &str,
    pr_heads: PrHeadsFn<'_>,
) -> Result<bool> {
    let heads = pr_heads(wt).await?;
    let git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .arg("-C")
            .arg(&wt.bare_repo_path)
            .args(args);
        cmd
    };
    for head in heads {
        if head == tip {
            return Ok(true);
        }
        // Exit 0: ancestor. Exit 1 or an unknown object: not provably covered.
        let status = git(&["merge-base", "--is-ancestor", tip, &head])
            .output()
            .await
            .context("failed to run `git merge-base`")?;
        if status.status.success() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What keeps a commit once the worktree and its branch are gone.
#[derive(Debug, Clone, Copy, PartialEq)]
enum KeptBy {
    /// Another branch or a remote-tracking ref.
    Refs,
    /// The merged PR.
    MergedPr,
}

/// What keeps `tip`, or `None` if removing `wt` would lose commits. When
/// `unattended`, only the merged PR counts.
async fn commits_kept_by(
    wt: &worktree_scanner::Worktree,
    status: &worktree_scanner::WorktreeStatus,
    tip: &str,
    unattended: bool,
    pr_heads: PrHeadsFn<'_>,
) -> Result<Option<KeptBy>> {
    let stale_remote = matches!(status, worktree_scanner::WorktreeStatus::RemoteDeleted);
    if !unattended
        && !has_unpreserved_commits(&wt.bare_repo_path, &wt.branch, tip, stale_remote).await?
    {
        return Ok(Some(KeptBy::Refs));
    }
    // A squash-merged PR leaves the tip on no other ref: accept it only if the
    // merged PR's head covers the tip.
    if matches!(status, worktree_scanner::WorktreeStatus::PrMerged)
        && tip_covered_by_merged_pr(wt, tip, pr_heads).await?
    {
        return Ok(Some(KeptBy::MergedPr));
    }
    Ok(None)
}

/// The `HEAD` of a checkout.
#[derive(Debug, PartialEq)]
struct Head {
    /// `None` if detached.
    branch: Option<String>,
    /// `None` on a branch without commits.
    commit: Option<String>,
}

async fn read_head(checkout: &Path) -> Result<Head> {
    let git = |args: &'static [&'static str]| async move {
        let out = bare_git(checkout, args)
            .output()
            .await
            .with_context(|| format!("failed to run `git {}`", args[0]))?;
        match out.status.code() {
            Some(0) => Ok(Some(
                String::from_utf8_lossy(&out.stdout).trim().to_string(),
            )),
            // With `--quiet`: `HEAD` is detached, or doesn't exist yet.
            Some(1) if out.stderr.is_empty() => Ok(None),
            _ => anyhow::bail!(
                "`git {}` failed: {}",
                args[0],
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        }
    };
    let branch = git(&["symbolic-ref", "--quiet", "HEAD"]).await?;
    let commit = git(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).await?;
    if branch.is_none() && commit.is_none() {
        anyhow::bail!("HEAD is broken");
    }
    let branch = branch.map(|name| match name.strip_prefix("refs/heads/") {
        Some(short) => short.to_string(),
        None => name,
    });
    Ok(Head { branch, commit })
}

/// The `HEAD` of a checkout in which no rebase, merge or the like is in progress.
/// Otherwise, or if that can't be checked, why the checkout has to stay.
async fn idle_head(checkout: &Path) -> Result<Head, String> {
    match crate::git::operation_in_progress(checkout).await {
        Ok(None) => {}
        Ok(Some(op)) => {
            let hint = crate::git::abandoned_operation_hint(op);
            return Err(format!("a {op} is in progress{hint}"));
        }
        Err(e) => {
            return Err(format!(
                "could not check whether a rebase or merge is in progress: {e:#}"
            ))
        }
    }
    read_head(checkout)
        .await
        .map_err(|e| format!("could not check what is checked out: {e:#}"))
}

/// A checkout that may be removed.
#[derive(Debug)]
struct CheckedHead {
    head: Head,
    /// What keeps the commits of a detached `HEAD`. `None` if on a branch.
    kept_by: Option<KeptBy>,
}

/// Checks whether the state of the checkout allows removing it without
/// `--force`. Returns its `HEAD` if so, or else why it has to stay.
///
/// Commits on the checked-out branch aren't checked, as [`remove_worktree`] does
/// that. With a detached `HEAD`, it and the branch are. `open_pr` is used if
/// `HEAD` is detached or the Minion merely stopped; other statuses show that the
/// work on the branch is over.
async fn check_checkout(
    wt: &worktree_scanner::Worktree,
    status: &worktree_scanner::WorktreeStatus,
    unattended: bool,
    minion_prs: &[(String, String)],
    pr_heads: PrHeadsFn<'_>,
    open_pr: Option<PrOpenFn>,
) -> Result<CheckedHead, String> {
    let head = idle_head(&wt.path).await?;
    let detached = match &head.branch {
        Some(branch) if *branch != wt.branch => {
            return Err(format!("branch {branch} was checked out since the scan"))
        }
        branch => branch.is_none(),
    };
    let mut head_kept_by = None;
    if detached {
        // `HEAD` first.
        let mut tips = vec![("it".to_string(), head.commit.clone())];
        if !wt.branch.is_empty() {
            let tip = resolve_branch_tip(&wt.bare_repo_path, &wt.branch)
                .await
                .map_err(|e| format!("HEAD is detached, and its branch can't be read: {e:#}"))?;
            tips.push((format!("branch {}", wt.branch), tip));
        }
        for (name, tip) in tips {
            let Some(tip) = tip else { continue };
            match commits_kept_by(wt, status, &tip, unattended, pr_heads).await {
                Ok(Some(by)) => {
                    head_kept_by.get_or_insert(by);
                }
                Ok(None) => {
                    return Err(format!(
                        "HEAD is detached, and {name} has commits that aren't pushed or merged"
                    ))
                }
                Err(e) => {
                    return Err(format!(
                        "HEAD is detached, and could not verify that {name} has no unpushed \
                         commits: {e:#}"
                    ))
                }
            }
        }
    }
    if detached && !wt.can_look_up_prs(minion_prs) {
        return Err(
            "HEAD is detached, and the registry has no branch or PR for it, so its PR may be open"
                .to_string(),
        );
    }
    let stopped = matches!(status, worktree_scanner::WorktreeStatus::MinionStopped);
    if let Some(open_pr) = open_pr.filter(|_| detached || stopped) {
        let detached = if detached {
            "HEAD is detached, and "
        } else {
            ""
        };
        match open_pr(wt, minion_prs).await {
            Ok(false) => {}
            Ok(true) => return Err(format!("{detached}its PR is open")),
            Err(e) => {
                return Err(format!(
                    "{detached}could not check whether its PR is open: {e:#}"
                ))
            }
        }
    }
    Ok(CheckedHead {
        head,
        kept_by: head_kept_by,
    })
}

/// Attempts to take the per-repository cleanup lock before giving up.
const REPO_LOCK_ATTEMPTS: u32 = if cfg!(test) { 2 } else { 20 };

/// Take an exclusive per-repository cleanup lock (`gru-clean.lock` inside the
/// bare repo; the file is left in place, only the `flock` on it matters).
///
/// The unpushed-commit check treats other branches as proof a commit is
/// preserved, so two concurrent cleanups of branches sharing a tip must not
/// run check-then-delete at the same time. Hold the returned file through
/// `git branch -D`; the lock is released when it is dropped.
async fn acquire_repo_cleanup_lock(bare_repo: &Path) -> Result<std::fs::File> {
    let path = bare_repo.join("gru-clean.lock");
    tokio::task::spawn_blocking(move || {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        crate::file_lock::lock_with_attempts(&file, REPO_LOCK_ATTEMPTS)
            .with_context(|| format!("another cleanup holds {}", path.display()))?;
        Ok(file)
    })
    .await
    .context("lock task panicked")?
}

/// A registry entry as seen right before deletion.
#[derive(Debug, Clone)]
struct RegistryOwner {
    id: String,
    /// Canonical checkout path and stored worktree path (raw if canonicalize fails).
    paths: Vec<PathBuf>,
    /// Canonical directory the agent runs in, when it differs from the stored
    /// worktree (a default `gru prompt` run from another checkout). Only counts
    /// when it lies inside the path being deleted: a prompt run from `~` does
    /// not own every worktree.
    run_dir: Option<PathBuf>,
    /// Whether the entry's PID/mode says the process is alive.
    pid_alive: bool,
    /// Whether the Minion waits for an answer to a question. It has no process,
    /// but its session and uncommitted work are needed later.
    waiting: bool,
    /// Whether that question is on its PR, so it matters as long as the PR is
    /// open, whatever becomes of the issue.
    pr_question: bool,
}

/// Snapshot registry entries for deletion-time ownership checks.
fn registry_owners(
    entries: Vec<(String, crate::minion_registry::MinionInfo)>,
) -> Vec<RegistryOwner> {
    entries
        .into_iter()
        .map(|(id, info)| {
            let canon = |p: PathBuf| p.canonicalize().unwrap_or(p);
            let paths = vec![canon(info.checkout_path()), canon(info.worktree.clone())];
            RegistryOwner {
                id,
                paths,
                run_dir: info.run_dir.clone().map(canon),
                pid_alive: registry_pid_alive(&info),
                waiting: info.waits_for_answer(),
                pr_question: info.pr_question.is_some(),
            }
        })
        .collect()
}

/// Takes a minion's exclusive lock for cleanup; `None` if it can't be taken
/// (held by a running process, or any error).
type AcquireFn<'a> = &'a dyn Fn(&str) -> Option<crate::minion_lock::MinionLock>;

/// Production [`AcquireFn`]: the real per-minion lockfile.
fn acquire_minion_lock(id: &str) -> Option<crate::minion_lock::MinionLock> {
    crate::minion_lock::MinionLock::try_acquire_for_cleanup(id).ok()
}

/// Why [`Claims`] refused a path.
#[derive(Debug, PartialEq)]
enum ClaimError {
    /// An owner is running (live PID or held lock), waits for an answer, or its
    /// lock couldn't be taken.
    Owner {
        id: String,
        /// Set when the blocker owns a directory enclosing the target rather than
        /// the target itself, so the user can tell why an unrelated minion matters.
        enclosing: Option<PathBuf>,
    },
    /// The registry couldn't be re-read right before deletion.
    Registry,
}

impl ClaimError {
    #[cfg(test)]
    fn id(&self) -> Option<&str> {
        match self {
            Self::Owner { id, .. } => Some(id),
            Self::Registry => None,
        }
    }
}

impl std::fmt::Display for ClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Owner { id, enclosing } => {
                write!(
                    f,
                    "Could not lock minion {} (running, waiting for an answer, or lock unavailable)",
                    id
                )?;
                if let Some(p) = enclosing {
                    write!(f, "; it owns enclosing directory {}", shorten_path(p))?;
                }
                Ok(())
            }
            Self::Registry => write!(f, "Could not re-read the minion registry"),
        }
    }
}

/// The checkout a scan judged terminal (PR merged / issue closed), carried
/// through every claim for one worktree.
///
/// The canonical path is captured while the checkout still exists. Owners
/// exempted on the first claim are remembered in `ids`, so later claims (after
/// `git worktree remove`, when a refreshed entry's `checkout_path()` falls back
/// to the minion dir) still treat them as judged.
struct JudgedCheckout {
    path: PathBuf,
    ids: HashSet<String>,
    /// GitHub says the work is over (PR merged / issue closed), so nobody will
    /// answer a question asked here any more. Other statuses don't show that.
    finished: bool,
    /// The PR is merged or closed, so nobody will answer a question there.
    pr_over: bool,
}

impl JudgedCheckout {
    fn new(checkout: &Path) -> Self {
        Self {
            path: checkout
                .canonicalize()
                .unwrap_or_else(|_| checkout.to_path_buf()),
            ids: HashSet::new(),
            finished: false,
            pr_over: false,
        }
    }
}

/// Reloads registry owners; `None` if the registry can't be read.
type RefreshFn<'a> = Box<dyn Fn() -> Option<Vec<RegistryOwner>> + 'a>;

/// Production [`RefreshFn`]: re-read `~/.gru/state/minions.json`.
fn reload_registry_owners() -> Option<Vec<RegistryOwner>> {
    crate::minion_registry::MinionRegistry::load(None)
        .ok()
        .map(|r| registry_owners(r.list()))
}

/// Exclusive locks taken by `gru clean` on minions whose files it is deleting.
///
/// Holding the lock (rather than probing it) means a worker, resume or attach
/// for that minion can't start between the status check and the deletion; it
/// sees contention and exits. Locks are held until registry cleanup finishes.
struct Claims<'a> {
    owners: Vec<RegistryOwner>,
    /// Minions alive at scan time (see [`ScanResult::alive_ids`]).
    scan_alive_ids: HashSet<String>,
    acquire: AcquireFn<'a>,
    /// Re-reads the registry before each claim, so an entry registered after
    /// the snapshot (e.g. a `gru prompt` that started on this checkout) is seen.
    refresh: Option<RefreshFn<'a>>,
    held: HashMap<String, crate::minion_lock::MinionLock>,
}

impl<'a> Claims<'a> {
    fn new(
        owners: Vec<RegistryOwner>,
        scan_alive_ids: HashSet<String>,
        acquire: AcquireFn<'a>,
    ) -> Self {
        Self {
            owners,
            scan_alive_ids,
            acquire,
            refresh: None,
            held: HashMap::new(),
        }
    }

    /// Re-read registry owners with `refresh` before every claim.
    fn with_refresh(mut self, refresh: RefreshFn<'a>) -> Self {
        self.refresh = Some(refresh);
        self
    }

    /// Every minion that may own `path`: registry entries whose paths contain it
    /// or are inside it, plus `extra_ids` (e.g. derived from directory names).
    fn owner_ids(&self, path: &Path, extra_ids: &[&str]) -> Vec<String> {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let mut ids: Vec<String> = Vec::new();
        for id in extra_ids {
            if !ids.iter().any(|i| i == id) {
                ids.push(id.to_string());
            }
        }
        for owner in &self.owners {
            let overlaps = owner
                .paths
                .iter()
                .any(|p| p.starts_with(&path) || path.starts_with(p))
                || owner.run_dir.as_ref().is_some_and(|r| r.starts_with(&path));
            if overlaps && !ids.contains(&owner.id) {
                ids.push(owner.id.clone());
            }
        }
        ids
    }

    /// Lock every owner of `path` for deletion. On success returns the IDs newly
    /// locked by this call (pass them to [`Claims::release`] if the path is then
    /// skipped). On failure returns the ID of an owner that is running or whose
    /// lock couldn't be taken, in which case nothing may be deleted.
    ///
    /// No owner is exempt: any PID-alive owner blocks. Used for orphans, which
    /// the scan never judged terminal.
    fn claim(&mut self, path: &Path, extra_id: Option<&str>) -> Result<Vec<String>, ClaimError> {
        self.claim_judged(path, None, extra_id)
    }

    /// [`Claims::claim`] with several extra IDs, taken all-or-nothing after a
    /// single registry refresh.
    fn claim_many(&mut self, path: &Path, extra_ids: &[&str]) -> Result<Vec<String>, ClaimError> {
        self.claim_ids(path, None, extra_ids)
    }

    /// [`Claims::claim_judged`] with a one-off [`JudgedCheckout`] (tests).
    #[cfg(test)]
    fn claim_judged_path(
        &mut self,
        root: &Path,
        judged: &Path,
        extra_id: Option<&str>,
    ) -> Result<Vec<String>, ClaimError> {
        self.claim_judged(root, Some(&mut JudgedCheckout::new(judged)), extra_id)
    }

    /// Like [`Claims::claim`], but `root` (the directory that may be deleted) is
    /// used for ownership and locking, while `judged` (the checkout the scan
    /// classified as PR merged / issue closed) decides which PID-only owners
    /// were already judged terminal. They differ for checkout/ layouts, where
    /// the minion dir is deleted. With `judged = None` nobody is exempt.
    fn claim_judged(
        &mut self,
        root: &Path,
        judged: Option<&mut JudgedCheckout>,
        extra_id: Option<&str>,
    ) -> Result<Vec<String>, ClaimError> {
        let extra: Vec<&str> = extra_id.into_iter().collect();
        self.claim_ids(root, judged, &extra)
    }

    /// Shared body of the claim methods.
    fn claim_ids(
        &mut self,
        root: &Path,
        mut judged: Option<&mut JudgedCheckout>,
        extra_ids: &[&str],
    ) -> Result<Vec<String>, ClaimError> {
        if let Some(refresh) = &self.refresh {
            // Fail closed: without a fresh registry we can't see new owners.
            self.owners = refresh().ok_or(ClaimError::Registry)?;
        }
        let ids = self.owner_ids(root, extra_ids);
        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let blocked = |id: &str| {
            let enclosing = self
                .owners
                .iter()
                .filter(|o| o.id == id)
                .flat_map(|o| o.paths.iter())
                .find(|p| canonical_root.starts_with(p) && **p != canonical_root)
                .cloned();
            ClaimError::Owner {
                id: id.to_string(),
                enclosing,
            }
        };
        // Owners that don't take the lock (e.g. `gru prompt` sessions) are only
        // visible by PID, so any live owner blocks deletion. The one exception is
        // an owner of exactly the judged checkout that was already alive at scan
        // time: the scan judged it terminal (PR merged / issue closed) for this
        // checkout. A live owner of an overlapping path (e.g. a prompt on
        // `<checkout>/src`) was never judged and always blocks.
        //
        // An owner waiting for an answer blocks too, even if it asked after the
        // scan, unless the scan found the work on this checkout finished.
        for id in &ids {
            let blocking = |o: &&RegistryOwner| &o.id == id && (o.pid_alive || o.waiting);
            for o in self.owners.iter().filter(blocking) {
                let exempt = judged.as_deref().is_some_and(|j| {
                    (j.ids.contains(id) || o.paths.contains(&j.path))
                        && (!o.pid_alive || self.scan_alive_ids.contains(id))
                        && (!o.waiting || if o.pr_question { j.pr_over } else { j.finished })
                });
                if !exempt {
                    return Err(blocked(id));
                }
                if let Some(j) = judged.as_deref_mut() {
                    j.ids.insert(id.clone());
                }
            }
        }
        let mut taken = Vec::new();
        for id in ids {
            if self.held.contains_key(&id) {
                continue;
            }
            match (self.acquire)(&id) {
                Some(lock) => taken.push((id, lock)),
                // Dropping `taken` releases the locks acquired so far.
                None => return Err(blocked(&id)),
            }
        }
        let newly: Vec<String> = taken.iter().map(|(id, _)| id.clone()).collect();
        self.held.extend(taken);
        Ok(newly)
    }

    /// Lock only the registry entry `id` (not other owners of its path). Used
    /// when nothing on disk will be deleted and only the entry is dropped, so
    /// running minions elsewhere under the same path don't block it.
    fn claim_entry(&mut self, id: &str) -> Result<Vec<String>, ClaimError> {
        if let Some(refresh) = &self.refresh {
            self.owners = refresh().ok_or(ClaimError::Registry)?;
        }
        let blocked = || ClaimError::Owner {
            id: id.to_string(),
            enclosing: None,
        };
        if self
            .owners
            .iter()
            .any(|o| o.id == id && (o.pid_alive || o.waiting))
        {
            return Err(blocked());
        }
        if self.held.contains_key(id) {
            return Ok(Vec::new());
        }
        match (self.acquire)(id) {
            Some(lock) => {
                self.held.insert(id.to_string(), lock);
                Ok(vec![id.to_string()])
            }
            None => Err(blocked()),
        }
    }

    /// Release locks taken for a path that was then skipped, so a resume or
    /// attach of that minion isn't refused while the rest of the clean runs.
    fn release(&mut self, ids: &[String]) {
        for id in ids {
            self.held.remove(id);
        }
    }

    fn holds(&self, id: &str) -> bool {
        self.held.contains_key(id)
    }
}

/// Locks every Minion that owns `dir` or something in it, so none can start
/// there while the locks are held. Fails if one of them is running or waits for
/// an answer.
pub(crate) fn lock_idle_owners(dir: &Path) -> Result<Vec<crate::minion_lock::MinionLock>> {
    let acquire = |id: &str| match crate::minion_lock::MinionLock::try_acquire_for_cleanup(id) {
        Ok(lock) => Some(lock),
        Err(e) => {
            let held = e.downcast_ref::<crate::session_claim::SessionClaimError>();
            if held.is_none() {
                log::warn!("⚠️  Failed to lock Minion {id}: {e:#}");
            }
            None
        }
    };
    let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire)
        .with_refresh(Box::new(reload_registry_owners));
    claims
        .claim(dir, None)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(claims.held.into_values().collect())
}

/// Why a branch stays although its worktree is gone.
const BRANCH_KEPT_REASON: &str =
    "it changed since it was checked, is checked out elsewhere, or no other ref preserves its commits";

/// The registry entry of a removed worktree.
struct RemovedEntry {
    /// The ID its directory name has, if any. Registry keys are just the ID ("M0pf").
    id: Option<String>,
    /// Where the worktree and its Minion directory were, raw and canonical, to
    /// find entries that the ID doesn't.
    paths: Vec<PathBuf>,
}

/// What [`remove_worktree`] did.
enum Removal {
    Removed {
        /// A note such as " (forced)", or empty.
        mode: &'static str,
        branch_kept: bool,
        /// Why the Minion directory had to stay, if it did.
        dir_kept: Option<String>,
        /// `None` if the branch or the Minion directory was kept: the registry
        /// entry then stays too.
        entry: Option<RemovedEntry>,
    },
    /// Kept for uncommitted changes. `None` if they couldn't be counted.
    Dirty(Option<DirtySummary>),
    /// Kept because a Minion may be using it.
    InUse(String),
    /// Kept because its branch has unpushed commits or a submodule has work of its
    /// own, or because either may be so.
    Unpushed(String),
    /// Kept for another reason.
    Kept(String),
    Failed(String),
}

struct RemoveOptions<'a> {
    force: bool,
    /// A question was open on the Minion's PR, which has ended.
    pr_question_ended: bool,
    /// Stricter checks, for a removal that nobody asked for: a Minion that waits
    /// for an answer keeps its worktree even if its work is over, and only the
    /// merged PR proves that commits aren't lost. Other refs may be out of date.
    /// Submodules have no PR, so for their commits remote-tracking branches do.
    /// Changes to tracked files always count, even to ones like `Cargo.lock`.
    ///
    /// Also finishes a removal that ended after the checkout was deleted.
    unattended: bool,
    /// The worktree as in the registry: the Minion directory, or in the legacy
    /// layout the checkout. If not given, the checkout's name decides.
    registry_dir: Option<&'a Path>,
    /// See [`ScanResult::minion_prs`].
    minion_prs: &'a [(String, String)],
    pr_heads: PrHeadsFn<'a>,
    open_pr: PrOpenFn,
    /// Runs after all checks, right before anything is deleted. If it fails,
    /// the worktree is kept.
    before_removal: Option<&'a dyn Fn() -> Result<()>>,
}

/// Removes one worktree with its branch and Minion directory, if all checks
/// allow it. Prints nothing. If the registry entry is to go too, its locks stay
/// in `claims`, and the caller removes it.
async fn remove_worktree(
    wt: &worktree_scanner::Worktree,
    status: &worktree_scanner::WorktreeStatus,
    work_dir: &Path,
    state_dir: &Path,
    claims: &mut Claims<'_>,
    options: RemoveOptions<'_>,
) -> Result<Removal> {
    let RemoveOptions {
        force,
        pr_question_ended,
        unattended,
        registry_dir,
        minion_prs,
        pr_heads,
        open_pr,
        before_removal,
    } = options;
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let around_checkout = match registry_dir {
        Some(dir) if canonical(dir) == canonical(&wt.path) => None,
        // Spelled like the checkout's path, which it is compared with below:
        // git resolves symlinks, and the registry doesn't.
        Some(dir) => {
            let parent = wt.path.parent();
            parent
                .filter(|parent| canonical(parent) == canonical(dir))
                .or(Some(dir))
        }
        None => minion_dir_of(wt),
    };

    // Capture paths before removal for fallback registry matching.
    // Include both the worktree path and its parent (minion_dir) since
    // registry entries store the minion_dir as `worktree`.
    let paths_for_fallback: Vec<PathBuf> = {
        let mut paths = vec![wt.path.clone()];
        if let Ok(canonical) = wt.path.canonicalize() {
            paths.push(canonical);
        }
        for dir in around_checkout.into_iter().chain(registry_dir) {
            paths.push(dir.to_path_buf());
            if let Ok(canonical) = dir.canonicalize() {
                paths.push(canonical);
            }
        }
        paths
    };

    // Lock every owner of this checkout before checking its status, and hold
    // the locks through deletion and registry cleanup. A minion may have
    // started (or resumed) since the scan; never remove a worktree whose owner
    // is running, even with --force.
    //
    // Claim the whole directory that may be deleted: for checkout/ layouts that
    // is the minion dir, so owners of sibling paths inside it are checked too.
    let minion_dir = deletable_minion_dir(around_checkout, work_dir);
    let deletion_root = minion_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| wt.path.clone());
    let mut judged = JudgedCheckout {
        finished: !unattended
            && matches!(
                status,
                worktree_scanner::WorktreeStatus::PrMerged
                    | worktree_scanner::WorktreeStatus::IssueClosed
            ),
        pr_over: !unattended
            && (pr_question_ended || matches!(status, worktree_scanner::WorktreeStatus::PrMerged)),
        ..JudgedCheckout::new(&wt.path)
    };
    // Also every minion named by an enclosing dir (a checkout at
    // `issue-1-M001/notes/checkout` sits inside M001's dir): it may hold its
    // lock without a registry entry.
    let enclosing = enclosing_minion_ids(&deletion_root, work_dir);
    let own_id = worktree_minion_id(wt);
    let mut claim_ids: Vec<&str> = own_id.as_deref().into_iter().collect();
    claim_ids.extend(enclosing.iter().map(String::as_str));
    let mut newly_claimed = match claims.claim_ids(&deletion_root, Some(&mut judged), &claim_ids) {
        Ok(ids) => ids,
        Err(e) => return Ok(Removal::InUse(e.to_string())),
    };

    let gone = unattended
        && matches!(wt.path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    let check_files = || async {
        if gone {
            return Ok(WorktreeFileStatus {
                has_modified: false,
                only_ephemeral: true,
                porcelain: String::new(),
            });
        }
        check_worktree_files(&wt.path).await
    };
    // Whether there is work that mustn't be deleted without --force.
    let is_dirty = |status: &WorktreeFileStatus| {
        let tracked = unattended && status.summary().modified > 0;
        status.has_modified && (!status.only_ephemeral || tracked)
    };

    // Check if worktree has modified/untracked files
    let file_status = match check_files().await {
        Ok(result) => result,
        Err(e) => {
            claims.release(&newly_claimed);
            return Ok(Removal::Failed(format!(
                "Error checking worktree status: {e:#}"
            )));
        }
    };

    // Without --force, never touch a worktree holding real uncommitted work.
    // Checked here rather than relying on `git worktree remove` refusing, so
    // the minion dir cleanup below can never run for a dirty checkout.
    if !force && is_dirty(&file_status) {
        claims.release(&newly_claimed);
        // Its changes are likely those of a rebase or merge.
        if let Ok(Some(op)) = crate::git::operation_in_progress(&wt.path).await {
            return Ok(Removal::Kept(format!("a {op} is in progress")));
        }
        return Ok(Removal::Dirty(Some(file_status.summary())));
    }

    // Without --force, keep a branch holding commits that exist nowhere else
    // (never pushed, not merged into another branch): `git branch -D` below
    // would drop them. Checked before any destructive step.
    // Serialize check-then-delete across concurrent cleanups of this repo
    // (held until this returns, i.e. through `git branch -D`).
    let _repo_lock = match acquire_repo_cleanup_lock(&wt.bare_repo_path).await {
        Ok(lock) => lock,
        Err(e) => {
            claims.release(&newly_claimed);
            return Ok(Removal::Kept(format!("{e:#}")));
        }
    };

    // The scan's result may be minutes old. Under the repo lock, since other
    // branches may be what keeps the commits of a detached HEAD.
    let mut head = None;
    if !force && !gone {
        match check_checkout(wt, status, unattended, minion_prs, pr_heads, Some(open_pr)).await {
            Ok(checked) => head = Some(checked),
            Err(reason) => {
                claims.release(&newly_claimed);
                return Ok(Removal::Kept(reason));
            }
        }
    }

    // A stopped Minion's open PR protects its worktree even with --force, as in
    // the scan. Without it, `check_checkout` did this.
    if force
        && matches!(status, worktree_scanner::WorktreeStatus::MinionStopped)
        && wt.can_look_up_prs(minion_prs)
    {
        let reason = match open_pr(wt, minion_prs).await {
            Ok(false) => None,
            Ok(true) => Some("its PR is open".to_string()),
            Err(e) => Some(format!("could not check whether its PR is open: {e:#}")),
        };
        if let Some(reason) = reason {
            claims.release(&newly_claimed);
            return Ok(Removal::Kept(reason));
        }
    }

    // Every status is guarded, `Merged` included: the scan ran before the
    // confirmation prompt and the minion lock, so the minion may have
    // committed since.
    // Tip the checks below were made against; deletion only proceeds if the
    // branch still points here, and whether other refs vouched for it.
    let mut checked: Option<(String, bool)> = None;
    let stale_remote = matches!(status, worktree_scanner::WorktreeStatus::RemoteDeleted);
    if !force {
        let tip = if wt.branch.is_empty() {
            Ok(None)
        } else {
            resolve_branch_tip(&wt.bare_repo_path, &wt.branch).await
        };
        let verdict = match tip {
            Ok(None) => Ok(false),
            Ok(Some(tip)) => commits_kept_by(wt, status, &tip, unattended, pr_heads)
                .await
                .map(|kept_by| {
                    checked = kept_by.map(|by| (tip, by == KeptBy::Refs));
                    kept_by.is_none()
                }),
            Err(e) => Err(e),
        };
        match verdict {
            Ok(false) => {}
            Ok(true) => {
                claims.release(&newly_claimed);
                let place = if unattended {
                    "in the merged PR"
                } else {
                    "on any other branch or remote"
                };
                return Ok(Removal::Unpushed(format!(
                    "Branch {} has commits not {place}",
                    wt.branch
                )));
            }
            Err(e) => {
                claims.release(&newly_claimed);
                return Ok(Removal::Unpushed(format!(
                    "Could not verify branch {} has no unpushed commits ({:#})",
                    wt.branch, e
                )));
            }
        }
    }

    // Decide about the minion dir before touching anything, so the outcome is
    // all-or-nothing: if the dir would be kept (other files next to
    // checkout/ without --force, or other checkouts inside it), keep the
    // checkout, branch and registry entry too, with their scan judgement.
    // Parents outside the workspace are never deleted, so not checked.
    if let Some(parent_dir) = minion_dir {
        let keep_reason = orphan_container_reason(parent_dir).or_else(|| {
            (!force)
                .then(|| untracked_content_reason(parent_dir, &wt.path))
                .flatten()
        });
        if let Some(reason) = keep_reason {
            claims.release(&newly_claimed);
            return Ok(Removal::Kept(reason));
        }
    }

    // Whether git has to be forced: for submodules, and for ephemeral files. If
    // there is work that mustn't be deleted without --force, what to return.
    let check_work = || async {
        // First, as the status then also shows most of what changes meanwhile.
        let has_submodules = !force
            && !gone
            && submodules::check(&wt.path)
                .await
                .map_err(|e| Removal::Unpushed(format!("{e:#}")))?;
        let fresh = check_files()
            .await
            .map_err(|e| Removal::Failed(format!("Error checking worktree status: {e:#}")))?;
        if !force && is_dirty(&fresh) {
            return Err(Removal::Dirty(Some(fresh.summary())));
        }
        let discards_ephemeral = fresh.has_modified && fresh.only_ephemeral;
        Ok((has_submodules, discards_ephemeral))
    };

    // The lock and PR-head waits above can take a while; re-read the checkout
    // status so auto-force never applies to edits made since the first check.
    // This must precede the final owner re-check, which is the last await
    // before removal.
    let (mut has_submodules, mut discards_ephemeral) = match check_work().await {
        Ok(found) => found,
        Err(kept) => {
            claims.release(&newly_claimed);
            return Ok(kept);
        }
    };

    // Acquire the exclusive clean barrier right before the final owner
    // re-check and destructive removal, so network calls like
    // `tip_covered_by_merged_pr` above never hold the global barrier
    // (issue #1032). Held through the deletion, until this returns.
    let _clean_barrier =
        match crate::minion_lock::CleanBarrier::enter_clean_in_dir_async(state_dir).await {
            Ok(guard) => guard,
            Err(e) => {
                claims.release(&newly_claimed);
                return Ok(Removal::Failed(format!(
                    "Failed to acquire clean barrier: {e:#}"
                )));
            }
        };

    // The wait for the barrier has no limit. git looks for changes itself right
    // before it deletes, but not if it is forced.
    if !force && (has_submodules || discards_ephemeral) {
        (has_submodules, discards_ephemeral) = match check_work().await {
            Ok(found) => found,
            Err(kept) => {
                claims.release(&newly_claimed);
                return Ok(kept);
            }
        };
    }

    // A rebase may have started, or a commit been made, during the checks above,
    // or the ref that keeps a detached HEAD's commits may have moved.
    if let Some(CheckedHead { head, kept_by }) = &head {
        let changed = match (idle_head(&wt.path).await, &head.commit, kept_by) {
            (Err(reason), ..) => Some(reason),
            (Ok(now), ..) if now != *head => Some("HEAD changed during cleanup".to_string()),
            (Ok(_), Some(tip), Some(KeptBy::Refs)) => {
                match has_unpreserved_commits(&wt.bare_repo_path, &wt.branch, tip, stale_remote)
                    .await
                {
                    Ok(false) => None,
                    Ok(true) => Some(
                        "HEAD is detached, and its only other reference changed during cleanup"
                            .to_string(),
                    ),
                    Err(e) => Some(format!(
                        "HEAD is detached, and could not verify that it has no unpushed commits: \
                         {e:#}"
                    )),
                }
            }
            _ => None,
        };
        if let Some(reason) = changed {
            claims.release(&newly_claimed);
            return Ok(Removal::Kept(reason));
        }
    }

    // Re-check owners right before the first destructive step: the status
    // check above awaited, and a lockless owner (e.g. a `gru prompt`) may have
    // registered on this checkout meanwhile.
    match claims.claim_ids(&deletion_root, Some(&mut judged), &claim_ids) {
        // Owners discovered by this re-check are released with the rest if
        // the removal below fails.
        Ok(more) => newly_claimed.extend(more),
        Err(e) => {
            claims.release(&newly_claimed);
            return Ok(Removal::InUse(e.to_string()));
        }
    }

    if let Some(Err(e)) = before_removal.map(|f| f()) {
        claims.release(&newly_claimed);
        return Ok(Removal::Kept(format!("{e:#}")));
    }

    // The directory's name may be that of another Minion, whose worktree is
    // elsewhere.
    let dirs = [canonical(&wt.path), canonical(&deletion_root)];
    let is_elsewhere = |id: &String| {
        claims.owners.iter().any(|owner| {
            owner.id == *id
                && !owner.paths.iter().any(|path| dirs.contains(path))
                && owner.paths.iter().any(|path| path.exists())
        })
    };
    // Unattended, only the paths decide.
    let entry_id = own_id.clone().filter(|id| !unattended && !is_elsewhere(id));

    // Decide whether to use --force flag
    // If user specified --force, use it; otherwise auto-force if only ephemeral
    // files, or for submodules, which were checked above
    let force_needed = force || discards_ephemeral || has_submodules;

    // Build command arguments - need to store string values to avoid lifetime issues
    let mut cmd = Command::new("git");
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .arg("-C")
        .arg(&wt.bare_repo_path)
        .arg("worktree")
        .arg("remove");

    // Ctrl-C stops the Lab, but mustn't stop git halfway: without its `.git`,
    // neither the Lab nor `gru clean` would touch what is left of the checkout.
    #[cfg(unix)]
    if unattended {
        cmd.process_group(0);
    }

    if force_needed {
        cmd.arg("--force");
    }

    cmd.arg(&wt.path);

    // Remove the worktree
    let status = cmd.output().await.with_context(|| {
        format!(
            "failed to run `git worktree remove{}` for path {} (bare repo: {})",
            if force_needed { " --force" } else { "" },
            wt.path.display(),
            wt.bare_repo_path.display(),
        )
    })?;

    // If the checkout is gone, this only drops git's record of it, if any.
    if gone || status.status.success() {
        // Also remove the branch from the bare repository
        let mut branch_kept = false;
        if let Some((tip, needs_ref_proof)) = &checked {
            // Compare-and-delete: keep the branch if it moved since the check.
            match delete_branch_if_unchanged(
                &wt.bare_repo_path,
                &wt.branch,
                tip,
                *needs_ref_proof,
                stale_remote,
            )
            .await
            {
                Ok(true) => {}
                Ok(false) => branch_kept = true,
                Err(e) => {
                    log::warn!("  Warning: Failed to delete branch: {:#}", e);
                    branch_kept = true;
                }
            }
        } else if force && !wt.branch.is_empty() {
            // A branch absent during verification is never deleted later
            // without --force: something may have recreated it.
            let branch_result = Command::new("git")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .arg("-C")
                .arg(&wt.bare_repo_path)
                .arg("branch")
                .arg("-D")
                .arg(&wt.branch)
                .output()
                .await;

            if let Err(e) = branch_result {
                log::warn!("  Warning: Failed to delete branch: {}", e);
            }
        }

        // For new-style layouts (checkout/ subdir), clean up the parent minion_dir
        // which contains metadata files (events.jsonl, .gru_pr_state.json, etc.)
        // `dir_kept` records why it had to stay, for the status line.
        // Only dirs inside the Gru work dir are candidates, so user-created
        // worktrees outside ~/.gru/ never lose their parent.
        let mut dir_kept: Option<String> = None;
        if let Some(parent_dir) = minion_dir {
            // Only remove the minion dir once git has actually removed the
            // checkout; never delete a checkout behind git's back.
            if branch_kept {
                // The branch (maybe unpushed work) stays, so keep the metadata
                // and registry entry that let Gru find it again.
                dir_kept = Some(format!("branch {} was kept", wt.branch));
            } else if wt.path.exists() {
                dir_kept = Some(format!("checkout {} still exists", wt.path.display()));
            } else if let Err(e) = claims
                .claim_ids(parent_dir, Some(&mut judged), &claim_ids)
                .map(|more| newly_claimed.extend(more))
            {
                // An owner appeared during removal; keep its metadata.
                dir_kept = Some(e.to_string());
            } else if let Some(reason) = (!force)
                .then(|| untracked_content_reason(parent_dir, &wt.path))
                .flatten()
            {
                // Besides Gru metadata the minion dir holds other files
                // (e.g. notes left next to checkout/). Keep it without
                // --force; its registry entry stays so a later run sees it.
                dir_kept = Some(reason);
            } else if let Some(reason) = orphan_container_reason(parent_dir) {
                dir_kept = Some(reason);
            } else if parent_dir.exists() {
                if let Err(e) = tokio::fs::remove_dir_all(parent_dir).await {
                    dir_kept = Some(format!("failed to remove it: {}", e));
                }
            }
        }

        let mode = if force {
            " (forced)"
        } else if discards_ephemeral {
            " (auto-forced for ephemeral files)"
        } else {
            ""
        };
        // If the minion dir was kept (an owner appeared, it holds other
        // checkouts, or deletion failed), keep the registry entries too: a
        // later run then finds the dir as an orphan instead of losing track
        // of it. Release this worktree's locks, since nothing else is removed.
        let minion_dir_retained = minion_dir.is_some_and(Path::exists);
        let entry_kept = minion_dir_retained || branch_kept;
        if entry_kept {
            claims.release(&newly_claimed);
        }

        Ok(Removal::Removed {
            mode,
            branch_kept,
            dir_kept,
            entry: (!entry_kept).then_some(RemovedEntry {
                id: entry_id,
                paths: paths_for_fallback,
            }),
        })
    } else {
        let stderr = String::from_utf8_lossy(&status.stderr);

        // Files changed between the status check and removal: git refused
        // because the worktree is now dirty. Report as a skip, not an error.
        let result = if stderr.contains("contains modified or untracked files") {
            // The earlier status is stale here (it was clean or ephemeral-only),
            // so re-check for an accurate summary.
            let fresh = check_worktree_files(&wt.path).await;
            Removal::Dirty(fresh.ok().map(|fresh| fresh.summary()))
        } else {
            // Actual error (not a dirty-worktree skip)
            Removal::Failed(format!("Error: {}", stderr.trim()))
        };
        claims.release(&newly_claimed);
        Ok(result)
    }
}

/// Removes the registry entries of worktrees that are gone.
async fn remove_registry_entries(
    mut registry_ids_to_remove: Vec<String>,
    registry_paths_to_remove: HashSet<PathBuf>,
    claims: &Claims<'_>,
    registry_dir: Option<&Path>,
) -> Result<()> {
    // First try by minion ID, then fall back to matching by worktree path for
    // any entries that weren't found by ID.
    // Only entries whose lock we hold may be removed; anything else matched by
    // path registered after we claimed the checkout and may be running.
    registry_ids_to_remove.retain(|id| claims.holds(id));
    let held_ids: HashSet<String> = claims.held.keys().cloned().collect();
    if registry_ids_to_remove.is_empty() && registry_paths_to_remove.is_empty() {
        return Ok(());
    }
    // `registry_dir` is `None` in production (the real state dir); tests pass
    // a temp dir so they never touch the user's registry.
    let registry_dir = registry_dir.map(Path::to_path_buf);
    tokio::task::spawn_blocking(move || -> Result<()> {
        let registry = &mut crate::minion_registry::MinionRegistry::load(registry_dir.as_deref())?;
        registry.remove_batch(&registry_ids_to_remove)?;

        // Fallback: find registry entries whose worktree path matches a removed worktree.
        // We compare against info.worktree (the minion_dir) directly rather than
        // checkout_path(), since after removal checkout_path() may resolve differently.
        // Paths were captured (both raw and canonical) before worktree removal.
        if !registry_paths_to_remove.is_empty() {
            let ids_by_path: Vec<String> = registry
                .list()
                .iter()
                .filter(|(id, info)| {
                    // Match against the stored worktree (minion_dir) path
                    registry_paths_to_remove.contains(&info.worktree) && held_ids.contains(id)
                })
                .map(|(id, _)| id.clone())
                .collect();
            if !ids_by_path.is_empty() {
                registry.remove_batch(&ids_by_path)?;
            }
        }
        Ok(())
    })
    .await
    .context("Registry task panicked")
    .and_then(|r| r)
}

/// Removes the worktree of a Minion whose PR has merged, with its branch and
/// registry entry, for `gru lab`. The checks are those of `gru clean` without
/// `--force`, but stricter (see [`RemoveOptions::unattended`]). `before_removal`
/// runs right before anything is deleted; if it fails, everything stays.
///
/// Returns why something was kept, or `None` if all of it is gone.
pub(crate) async fn remove_merged_worktree(
    ws: &workspace::Workspace,
    wt: &worktree_scanner::Worktree,
    registry_dir: &Path,
    before_removal: &dyn Fn() -> Result<()>,
) -> Result<Option<String>> {
    // With no Minion known to have been alive before, any that is alive blocks.
    let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire_minion_lock)
        .with_refresh(Box::new(reload_registry_owners));
    let options = RemoveOptions {
        force: false,
        pr_question_ended: false,
        unattended: true,
        registry_dir: Some(registry_dir),
        minion_prs: &[],
        pr_heads: &github_pr_heads,
        open_pr: github_has_open_pr,
        before_removal: Some(before_removal),
    };
    let status = worktree_scanner::WorktreeStatus::PrMerged;
    let work_dir = canonical_work_dir(ws);
    let kept = match remove_worktree(wt, &status, &work_dir, ws.state(), &mut claims, options)
        .await?
    {
        Removal::Removed {
            branch_kept,
            dir_kept,
            entry,
            ..
        } => {
            if let Some(entry) = entry {
                let ids = entry.id.into_iter().collect();
                let paths = entry.paths.into_iter().collect();
                remove_registry_entries(ids, paths, &claims, None)
                    .await
                    .context("The worktree is gone, but its registry entry isn't")?;
            }
            if branch_kept {
                Some(format!(
                    "the worktree is gone, but branch {} was kept: {BRANCH_KEPT_REASON}",
                    wt.branch
                ))
            } else {
                dir_kept.map(|reason| {
                    format!("the worktree is gone, but its Minion directory was kept: {reason}")
                })
            }
        }
        Removal::Dirty(Some(summary)) => Some(format!("uncommitted changes ({summary})")),
        Removal::Dirty(None) => Some("uncommitted changes".to_string()),
        Removal::InUse(reason) | Removal::Unpushed(reason) | Removal::Kept(reason) => Some(reason),
        Removal::Failed(error) => anyhow::bail!(error),
    };
    Ok(kept)
}

/// Remove cleanable worktrees and orphaned registry entries from disk.
///
/// Also prunes stale worktree references from bare repos. Handles git worktree
/// removal, branch deletion, minion directory cleanup, and batch registry entry
/// removal. Returns the process exit code (0 or 1).
async fn remove_worktrees(
    ws: &workspace::Workspace,
    scan: &ScanResult,
    force: bool,
    owners: Vec<RegistryOwner>,
    acquire: AcquireFn<'_>,
    refresh: Option<RefreshFn<'_>>,
    registry_dir: Option<&Path>,
) -> Result<i32> {
    remove_worktrees_with(
        ws,
        scan,
        force,
        owners,
        acquire,
        refresh,
        registry_dir,
        &github_pr_heads,
        github_has_open_pr,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn remove_worktrees_with(
    ws: &workspace::Workspace,
    scan: &ScanResult,
    force: bool,
    owners: Vec<RegistryOwner>,
    acquire: AcquireFn<'_>,
    refresh: Option<RefreshFn<'_>>,
    registry_dir: Option<&Path>,
    pr_heads: PrHeadsFn<'_>,
    open_pr: PrOpenFn,
) -> Result<i32> {
    let mut claims = Claims::new(owners, scan.alive_ids.clone(), acquire);
    if let Some(refresh) = refresh {
        claims = claims.with_refresh(refresh);
    }
    let work_dir = canonical_work_dir(ws);

    // Prune stale worktree references from bare repos
    if !scan.stale_bare_repos.is_empty() {
        let mut pruned = 0;
        for (bare_repo, count) in &scan.stale_bare_repos {
            // A directory may have been moved during a rebase since the scan.
            if !force {
                let reason = match worktree_scanner::missing_detached_worktrees(bare_repo).await {
                    Ok(missing) => missing
                        .first()
                        .map(|path| missing_detached_reason(bare_repo, path)),
                    Err(e) => Some(format!("could not check its worktrees: {e:#}")),
                };
                if let Some(reason) = reason {
                    println!("Not pruning {}: {reason}\n", shorten_path(bare_repo));
                    continue;
                }
            }
            let output = Command::new("git")
                .arg("-C")
                .arg(bare_repo.as_path())
                .arg("worktree")
                .arg("prune")
                .output()
                .await;

            match output {
                Ok(result) if result.status.success() => pruned += count,
                Ok(result) => {
                    log::warn!(
                        "Warning: git worktree prune failed for {}: {}",
                        bare_repo.display(),
                        String::from_utf8_lossy(&result.stderr)
                    );
                }
                Err(e) => {
                    log::warn!(
                        "Warning: Failed to run git worktree prune for {}: {}",
                        bare_repo.display(),
                        e
                    );
                }
            }
        }
        println!("Pruned {} stale worktree reference(s).\n", pruned);
    }

    println!("\nRemoving worktrees...");
    let mut removed = 0;
    let mut failed = 0;
    let mut skipped = 0;
    let mut skipped_active = 0;
    // Skipped for a reason other than uncommitted changes (the minion dir holds
    // other files or checkouts).
    let mut skipped_kept = 0;
    // Worktree and branch removed, but the minion dir had to be kept.
    let mut dirs_kept = 0;
    // Collect minion IDs to remove from registry in a single batch
    let mut registry_ids_to_remove: Vec<String> = Vec::new();
    // Collect worktree paths for fallback registry matching.
    // We store both canonical and raw paths before removal (dirs won't exist after).
    // We also store the parent (minion_dir) since registry entries store that as `worktree`.
    let mut registry_paths_to_remove: HashSet<PathBuf> = HashSet::new();

    for (wt, status) in &scan.cleanable {
        let label = worktree_label(wt);
        print!("Removing {}... ", label);
        std::io::stdout().flush()?;

        let checkout = wt.path.canonicalize().unwrap_or_else(|_| wt.path.clone());
        let options = RemoveOptions {
            force,
            pr_question_ended: scan.ended_pr_questions.contains(&checkout),
            unattended: false,
            registry_dir: None,
            minion_prs: scan
                .minion_prs
                .get(&checkout)
                .map(Vec::as_slice)
                .unwrap_or_default(),
            pr_heads,
            open_pr,
            before_removal: None,
        };
        match remove_worktree(wt, status, &work_dir, ws.state(), &mut claims, options).await? {
            Removal::Removed {
                mode,
                branch_kept,
                dir_kept,
                entry,
            } => {
                removed += 1;
                if branch_kept {
                    // Printed (not logged) so `--quiet` cannot hide it.
                    println!("✓{} worktree removed, branch kept", mode);
                    println!(
                        "  ⚠ Branch {} kept: {}; use 'gru clean --force' to remove it",
                        wt.branch, BRANCH_KEPT_REASON
                    );
                } else if dir_kept.is_some() {
                    println!("✓{} worktree and branch removed", mode);
                } else {
                    println!("✓{}", mode);
                }
                if let Some(reason) = dir_kept {
                    println!("  ⚠ Minion dir kept: {}", reason);
                    if let Some(parent_dir) = minion_dir_of(wt) {
                        println!("    {}", shorten_path(parent_dir));
                    }
                    dirs_kept += 1;
                }
                // Queued for batch registry removal below.
                if let Some(entry) = entry {
                    registry_ids_to_remove.extend(entry.id);
                    registry_paths_to_remove.extend(entry.paths);
                }
            }
            Removal::Dirty(summary) => {
                println!("skipped");
                match summary {
                    Some(summary) => {
                        println!("  ⚠ Worktree has uncommitted changes ({})", summary);
                        println!("    Use 'gru clean --force' to remove anyway, or inspect with:");
                    }
                    None => println!(
                        "  ⚠ Worktree changed during cleanup and now has uncommitted changes"
                    ),
                }
                println!("    cd {}", shorten_path(&wt.path));
                skipped += 1;
            }
            Removal::InUse(reason) => {
                println!("skipped");
                println!("  ⚠ {}; not removing", reason);
                skipped_active += 1;
            }
            Removal::Kept(reason) => {
                println!("skipped");
                println!("  ⚠ {}; not removing", reason);
                skipped_kept += 1;
            }
            Removal::Unpushed(reason) => {
                println!("skipped");
                println!("  ⚠ {}; use 'gru clean --force' to remove anyway", reason);
                skipped_kept += 1;
            }
            Removal::Failed(error) => {
                println!("✗");
                log::error!("  {}", error);
                failed += 1;
            }
        }
    }

    // Clean up orphaned registry entries
    if !scan.orphaned_minions.is_empty() {
        println!("\nCleaning orphaned registry entries...");
        let outcome = clean_orphans_with_barrier(
            &scan.orphaned_minions,
            &work_dir,
            force,
            &mut claims,
            Some(ws.state()),
        )
        .await?;
        registry_ids_to_remove.extend(outcome.registry_ids);
        removed += outcome.removed;
        failed += outcome.failed;
        skipped += outcome.skipped_dirty;
        skipped_active += outcome.skipped_active;
        skipped_kept += outcome.skipped_worktrees;
    }

    if let Err(e) = remove_registry_entries(
        registry_ids_to_remove,
        registry_paths_to_remove,
        &claims,
        registry_dir,
    )
    .await
    {
        log::warn!("Warning: Failed to update registry after cleanup: {:#}", e);
    }

    // Release cleanup locks only after the registry is updated.
    drop(claims);

    print!("\nSummary: {} removed", removed);
    if skipped > 0 {
        print!(", {} skipped (dirty)", skipped);
    }
    if skipped_kept > 0 {
        print!(", {} skipped (kept)", skipped_kept);
    }
    if skipped_active > 0 {
        print!(", {} skipped (running)", skipped_active);
    }
    if failed > 0 {
        print!(", {} failed", failed);
    }
    if dirs_kept > 0 {
        print!(
            " ({} minion dir{} kept)",
            dirs_kept,
            if dirs_kept == 1 { "" } else { "s" }
        );
    }
    println!();

    Ok(if failed > 0 { 1 } else { 0 })
}

/// Result of cleaning orphaned registry entries.
#[derive(Debug, Default)]
struct OrphanCleanOutcome {
    /// Minion IDs whose registry entries should be removed.
    registry_ids: Vec<String>,
    removed: usize,
    failed: usize,
    /// Directories left alone because they hold uncommitted changes (no --force).
    skipped_dirty: usize,
    /// Entries left alone because their minion is running (lock held).
    skipped_active: usize,
    /// Entries left alone because git does have a worktree there.
    skipped_worktrees: usize,
}

/// The repository whose linked worktree `dir` or its `checkout/` is, if one is.
/// Fails if git can't tell, e.g. because the repository is gone.
async fn linked_worktree_repo(dir: &Path) -> Result<Option<PathBuf>> {
    for checkout in [dir.to_path_buf(), dir.join("checkout")] {
        // A repository of its own has a `.git` directory, not a file.
        let is_link = checkout
            .join(".git")
            .symlink_metadata()
            .is_ok_and(|m| !m.is_dir());
        if !is_link {
            continue;
        }
        let out = bare_git(&checkout, &["rev-parse", "--git-dir", "--git-common-dir"])
            .output()
            .await
            .context("failed to run `git rev-parse`")?;
        if !out.status.success() {
            anyhow::bail!(
                "`git rev-parse` failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let (git_dir, common_dir) = stdout
            .trim_end()
            .split_once('\n')
            .context("unexpected output of `git rev-parse`")?;
        let git_dir = checkout.join(git_dir).canonicalize()?;
        let common_dir = checkout.join(common_dir).canonicalize()?;
        if git_dir != common_dir {
            return Ok(Some(common_dir));
        }
    }
    Ok(None)
}

/// Why a directory for which [`linked_worktree_repo`] found `repo` is kept.
fn linked_reason(repo: &Path) -> String {
    format!("it is a git worktree of {}", shorten_path(repo))
}

/// Git checkouts (directories with a `.git` entry) strictly beneath `dir`.
///
/// Doesn't descend into a checkout once found, and doesn't follow symlinks.
/// Any traversal error is returned so callers can fail closed.
fn nested_checkouts(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let child = entry.path();
            if child.file_name().map(|n| n == ".git").unwrap_or(false) {
                continue;
            }
            if has_git_entry(&child) {
                found.push(child);
            } else {
                stack.push(child);
            }
        }
    }
    Ok(found)
}

/// Why an orphan directory must never be deleted (even with `--force`), if any.
///
/// A directory containing git checkouts other than its own `checkout/` is a
/// container (e.g. a stopped `gru prompt --worktree ~/.gru/work/owner/repo/minion`);
/// deleting it would take other minions' worktrees with it. Fails closed if the
/// tree can't be walked.
fn orphan_container_reason(dir: &Path) -> Option<String> {
    if !dir.exists() {
        return None;
    }
    if has_git_entry(dir) {
        // The directory is itself a checkout; nested repos are part of it.
        return None;
    }
    let own_checkout = dir.join("checkout");
    match nested_checkouts(dir) {
        Ok(found) => {
            let others: Vec<_> = found.into_iter().filter(|p| *p != own_checkout).collect();
            if others.is_empty() {
                None
            } else {
                Some(format!(
                    "directory contains {} other git checkout(s), e.g. {}",
                    others.len(),
                    shorten_path(&others[0])
                ))
            }
        }
        Err(e) => Some(format!("unable to inspect directory contents: {}", e)),
    }
}

/// Files Gru itself writes into a minion dir; safe to discard.
pub(crate) fn is_gru_metadata_file(name: &str) -> bool {
    use crate::commands::fix::{EXTRA_CONTEXT_FILENAME, PROMPT_FILENAME};
    matches!(
        name,
        "events.jsonl" | ".gru_pr_state.json" | "PR_DESCRIPTION.md"
    ) || name == crate::ci::FOLLOW_UP_MARKER
        || name == PROMPT_FILENAME
        || name == EXTRA_CONTEXT_FILENAME
}

/// For a directory with no `.git`: a reason to keep it if it holds anything
/// besides Gru metadata and ephemeral files (walked recursively, without
/// following symlinks; `skip` is not descended into). Fails closed on errors.
fn untracked_content_reason(dir: &Path, skip: &Path) -> Option<String> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = match std::fs::read_dir(&current) {
            Ok(e) => e,
            Err(e) => {
                return Some(format!(
                    "unable to inspect {}: {}",
                    shorten_path(&current),
                    e
                ))
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    return Some(format!(
                        "unable to inspect {}: {}",
                        shorten_path(&current),
                        e
                    ))
                }
            };
            let path = entry.path();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            // Only a `checkout/` *directory* is handled separately; a user file
            // that happens to be named `checkout` is content like any other.
            if is_dir && path == skip {
                continue;
            }
            if is_dir {
                stack.push(path);
                continue;
            }
            let rel = path.strip_prefix(dir).unwrap_or(&path);
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            // Gru writes its metadata only directly into the minion dir, so the
            // name allowlist applies to immediate children only; a user's
            // `notes/prompt.txt` is still user content.
            let is_metadata = path.parent() == Some(dir) && is_gru_metadata_file(name);
            if !(is_metadata || is_ephemeral_file(rel)) {
                return Some(format!(
                    "{} holds files Gru didn't create (e.g. {}) and no git checkout to \
                     check them against; inspect it before forcing",
                    shorten_path(dir),
                    rel.display()
                ));
            }
        }
    }
    None
}

/// Why an orphan directory must not be deleted without `--force`, if any.
///
/// Any directory that is (or contains) a git checkout with real uncommitted
/// changes is protected. If its status can't be determined, it is protected too.
async fn orphan_dirty_reason(dir: &Path) -> Option<String> {
    // A non-empty `checkout/` without `.git` is a checkout whose git metadata is
    // gone (the registry path then falls back to the minion dir). Its status
    // can't be checked, so its files are treated as uncommitted work.
    let own_checkout = dir.join("checkout");
    let is_dir = own_checkout
        .symlink_metadata()
        .map(|m| m.is_dir())
        .unwrap_or(false);
    // Only when `dir` itself isn't a checkout: in a checkout stored directly
    // (legacy layout, `gru prompt --worktree <checkout>`), a `checkout/` folder
    // is ordinary tracked content and git status below covers it.
    if is_dir && !has_git_entry(dir) && !has_git_entry(&own_checkout) {
        let has_files = std::fs::read_dir(&own_checkout)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(true);
        if has_files {
            return Some(format!(
                "{} has files but no .git, so its changes can't be checked; inspect it \
                 before forcing",
                shorten_path(&own_checkout)
            ));
        }
    }

    // The directory itself may be a checkout stored directly (legacy layout, or
    // `gru prompt --worktree <checkout>`) whose `.git` is gone. With no git
    // metadata anywhere, only Gru metadata and ephemeral files may be discarded;
    // anything else could be uncommitted work.
    if !has_git_entry(dir) {
        if let Some(reason) = untracked_content_reason(dir, &own_checkout) {
            return Some(reason);
        }
    }

    let candidates = [dir.to_path_buf(), own_checkout];
    for checkout in candidates.iter().filter(|p| has_git_entry(p)) {
        match check_worktree_files(checkout).await {
            Ok(st) if st.has_modified && !st.only_ephemeral => {
                return Some(format!(
                    "uncommitted changes ({})",
                    count_dirty_files(&st.porcelain)
                ));
            }
            Ok(_) => {}
            // Typically a broken `.git` pointer (bare repo deleted or re-cloned,
            // worktree admin dir gone). It fails the same way on every run, so say
            // so instead of implying there are uncommitted changes.
            Err(e) => {
                return Some(format!(
                    "git status failed, worktree metadata may be missing ({:#}); inspect {} \
                     before forcing",
                    e,
                    checkout.display()
                ))
            }
        }
    }
    None
}

/// Remove orphaned entries' directories (when inside `work_dir`) and collect the
/// IDs whose registry entries should be dropped. Directories outside the workspace
/// are left in place, but their registry entries are still removed.
#[cfg(test)]
async fn clean_orphans(
    orphans: &[(String, PathBuf)],
    work_dir: &Path,
    force: bool,
    claims: &mut Claims<'_>,
) -> Result<OrphanCleanOutcome> {
    clean_orphans_with_barrier(orphans, work_dir, force, claims, None).await
}

async fn clean_orphans_with_barrier(
    orphans: &[(String, PathBuf)],
    work_dir: &Path,
    force: bool,
    claims: &mut Claims<'_>,
    barrier_state_dir: Option<&Path>,
) -> Result<OrphanCleanOutcome> {
    let mut outcome = OrphanCleanOutcome::default();
    for (minion_id, path) in orphans {
        print!("  Removing {} ({})... ", minion_id, path.display());
        std::io::stdout().flush()?;

        // Decide first whether anything on disk will be deleted.
        let action = classify_orphan_path(path, work_dir);
        let mut kept_reason = action.kept_reason().map(str::to_string);
        let container_reason = match &action {
            OrphanDirAction::Remove(canonical_path) => orphan_container_reason(canonical_path),
            _ => None,
        };
        let deletes_files =
            matches!(action, OrphanDirAction::Remove(_)) && container_reason.is_none();

        // The minion (or another registry entry sharing this path) may have
        // started since the scan. Never touch a running one; hold the locks
        // through deletion and registry cleanup.
        let claimed = if deletes_files {
            // Lock the registry ID, every other owner of the path, and every
            // minion ID parsed from the directory or its ancestors: such a
            // process may hold its lock without a matching registry entry.
            // That includes minions named by any enclosing directory (a prompt
            // run in `<minion_dir>/notes` sits inside that minion's dir).
            let enclosing = enclosing_minion_ids(path, work_dir);
            let mut ids: Vec<&str> = vec![minion_id.as_str()];
            ids.extend(enclosing.iter().map(String::as_str));
            claims.claim_many(path, &ids)
        } else {
            // Registry-only: nothing is deleted, so only this entry's own lock
            // matters. Running minions inside a kept container don't block
            // dropping a stale prompt entry for it.
            claims.claim_entry(minion_id)
        };
        let mut newly_claimed = match claimed {
            Ok(ids) => ids,
            Err(e) => {
                println!("skipped ({})", e);
                outcome.skipped_active += 1;
                continue;
            }
        };

        match action {
            OrphanDirAction::Missing => {}
            OrphanDirAction::Remove(canonical_path) => {
                // Never delete a directory holding other checkouts, even with --force.
                // Keep it and drop only this entry, like a path outside the workspace.
                if let Some(reason) = container_reason {
                    kept_reason = Some(reason);
                } else {
                    // Not an orphan if git has a worktree there. The scan missed it,
                    // or it couldn't list that repository's worktrees.
                    let linked = linked_worktree_repo(&canonical_path).await;
                    if let Ok(Some(repo)) = &linked {
                        println!("skipped");
                        println!(
                            "    ⚠ {}; if a later 'gru clean' doesn't list it either, remove it \
                             with 'git worktree remove'",
                            linked_reason(repo)
                        );
                        claims.release(&newly_claimed);
                        outcome.skipped_worktrees += 1;
                        continue;
                    }
                    // Without --force, never delete a directory holding uncommitted work
                    // (the path itself, or a checkout/ beneath it), or one that may be
                    // a worktree.
                    if !force {
                        let unsure = linked.err().map(|e| {
                            format!("could not check whether it is a git worktree ({e:#})")
                        });
                        if let Some(reason) = orphan_dirty_reason(&canonical_path).await.or(unsure)
                        {
                            println!("skipped");
                            println!("    ⚠ {}; use 'gru clean --force' to remove", reason);
                            claims.release(&newly_claimed);
                            outcome.skipped_dirty += 1;
                            continue;
                        }
                    }
                    // Acquire the exclusive clean barrier right before the final
                    // owner re-check and directory removal so in-flight checkout
                    // creation/reuse finishes registering first (issue #1032).
                    let _clean_barrier = if let Some(state_dir) = barrier_state_dir {
                        match crate::minion_lock::CleanBarrier::enter_clean_in_dir_async(state_dir)
                            .await
                        {
                            Ok(guard) => Some(guard),
                            Err(e) => {
                                println!("✗");
                                log::error!("  Failed to acquire clean barrier: {:#}", e);
                                claims.release(&newly_claimed);
                                outcome.failed += 1;
                                continue;
                            }
                        }
                    } else {
                        None
                    };
                    // Re-check owners after the awaited dirty check, right before deleting.
                    match claims.claim(path, Some(minion_id)) {
                        Ok(more) => newly_claimed.extend(more),
                        Err(e) => {
                            println!("skipped ({})", e);
                            claims.release(&newly_claimed);
                            outcome.skipped_active += 1;
                            continue;
                        }
                    }
                    if let Err(e) = tokio::fs::remove_dir_all(&canonical_path).await {
                        println!("✗");
                        log::error!("  Error removing directory: {}", e);
                        claims.release(&newly_claimed);
                        outcome.failed += 1;
                        continue;
                    }
                }
            }
            // The directory isn't ours to delete (e.g. a `gru prompt` session run in
            // a regular checkout, or the work dir itself), so leave it alone but
            // still drop the registry entry.
            OrphanDirAction::OutsideWorkspace
            | OrphanDirAction::WorkDirItself
            | OrphanDirAction::InsideCheckout => {}
            OrphanDirAction::CanonicalizeFailed(e) => {
                println!("✗");
                log::warn!(
                    "  Skipping removal: failed to canonicalize {} ({})",
                    path.display(),
                    e
                );
                claims.release(&newly_claimed);
                outcome.failed += 1;
                continue;
            }
        }

        outcome.registry_ids.push(minion_id.clone());
        if let Some(reason) = kept_reason {
            println!("✓ (registry only; {}, left in place)", reason);
        } else {
            println!("✓");
        }
        outcome.removed += 1;
    }
    Ok(outcome)
}

/// Handles the clean command to remove merged/closed worktrees
pub(crate) async fn handle_clean(dry_run: bool, force: bool, base_branch: &str) -> Result<i32> {
    let ws = workspace::Workspace::new().context("Failed to initialize workspace")?;

    let scan = match scan_worktrees(&ws, base_branch, force).await? {
        Some(scan) => scan,
        None => return Ok(0),
    };

    if !display_scan_results(&ws, &scan).await {
        return Ok(0);
    }

    let total_cleanable = scan.cleanable.len() + scan.orphaned_minions.len();

    if dry_run {
        println!("Dry run mode - nothing was removed.");
        return Ok(0);
    }

    if !confirm_removal(total_cleanable, force).await? {
        return Ok(0);
    }

    // Snapshot registry owners after confirmation, which may have waited a while.
    let owners = with_registry(|registry| Ok(registry_owners(registry.list())))
        .await
        .context("Failed to load minion registry before cleanup")?;

    remove_worktrees(
        &ws,
        &scan,
        force,
        owners,
        &acquire_minion_lock,
        Some(Box::new(reload_registry_owners)),
        None,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_ephemeral_file_events_log() {
        // Kept as ephemeral for legacy worktrees where it lives at git root
        assert!(is_ephemeral_file(Path::new("events.jsonl")));
    }

    #[test]
    fn test_is_ephemeral_file_cargo_lock() {
        assert!(is_ephemeral_file(Path::new("Cargo.lock")));
    }

    #[test]
    fn test_is_ephemeral_file_ds_store() {
        assert!(is_ephemeral_file(Path::new(".DS_Store")));
    }

    #[test]
    fn test_is_ephemeral_file_thumbs_db() {
        assert!(is_ephemeral_file(Path::new("Thumbs.db")));
    }

    #[test]
    fn test_is_ephemeral_file_pr_description() {
        // Kept as ephemeral for legacy worktrees where it lives at git root
        assert!(is_ephemeral_file(Path::new("PR_DESCRIPTION.md")));
    }

    #[test]
    fn test_is_ephemeral_file_target_dir() {
        assert!(is_ephemeral_file(Path::new("target/debug/gru")));
        assert!(is_ephemeral_file(Path::new("target/release/gru")));
    }

    #[test]
    fn test_is_ephemeral_file_ide_configs() {
        assert!(is_ephemeral_file(Path::new(".vscode/settings.json")));
        assert!(is_ephemeral_file(Path::new(".idea/workspace.xml")));
        assert!(is_ephemeral_file(Path::new(".vs/config.json")));
    }

    #[test]
    fn test_is_ephemeral_file_node_modules() {
        assert!(is_ephemeral_file(Path::new(
            "node_modules/package/index.js"
        )));
    }

    #[test]
    fn test_is_ephemeral_file_build_dirs() {
        assert!(is_ephemeral_file(Path::new("dist/bundle.js")));
        assert!(is_ephemeral_file(Path::new("build/output.js")));
        assert!(is_ephemeral_file(Path::new(".next/cache")));
        assert!(is_ephemeral_file(Path::new(".cache/data")));
    }

    #[test]
    fn test_is_ephemeral_file_log_files() {
        assert!(is_ephemeral_file(Path::new("debug.log")));
        assert!(is_ephemeral_file(Path::new("error.log")));
        assert!(is_ephemeral_file(Path::new("output.log")));
    }

    #[test]
    fn test_is_not_ephemeral_file_source_code() {
        assert!(!is_ephemeral_file(Path::new("src/main.rs")));
        assert!(!is_ephemeral_file(Path::new("src/commands/clean.rs")));
    }

    #[test]
    fn test_is_not_ephemeral_file_config_files() {
        assert!(!is_ephemeral_file(Path::new("Cargo.toml")));
        assert!(!is_ephemeral_file(Path::new("package.json")));
        assert!(!is_ephemeral_file(Path::new(".gitignore")));
    }

    #[test]
    fn test_is_not_ephemeral_file_documentation() {
        assert!(!is_ephemeral_file(Path::new("README.md")));
        assert!(!is_ephemeral_file(Path::new("CLAUDE.md")));
        assert!(!is_ephemeral_file(Path::new("docs/design.md")));
    }

    #[test]
    fn test_is_not_ephemeral_file_tests() {
        assert!(!is_ephemeral_file(Path::new("tests/integration_test.rs")));
    }

    // Edge case tests for path component matching
    #[test]
    fn test_path_component_matching_no_false_positives() {
        // These should NOT be considered ephemeral (false positive prevention)
        assert!(!is_ephemeral_file(Path::new("target_backup/file.txt")));
        assert!(!is_ephemeral_file(Path::new("building/config.yaml")));
        assert!(!is_ephemeral_file(Path::new("dist_old/bundle.js")));
        assert!(!is_ephemeral_file(Path::new(".vscode_settings/foo.json")));
    }

    #[test]
    fn test_path_component_matching_nested_ephemeral() {
        // Nested paths with ephemeral components should be ephemeral
        assert!(is_ephemeral_file(Path::new("src/target/debug/gru")));
        assert!(is_ephemeral_file(Path::new(
            "foo/bar/node_modules/pkg/index.js"
        )));
    }

    // --- extract_minion_id_from_dir tests ---

    #[test]
    fn test_extract_minion_id_standard() {
        assert_eq!(extract_minion_id_from_dir("issue-387-M0pf"), "M0pf");
        assert_eq!(extract_minion_id_from_dir("issue-42-M001"), "M001");
        assert_eq!(extract_minion_id_from_dir("issue-1-M0tk"), "M0tk");
    }

    #[test]
    fn test_extract_minion_id_large_issue_number() {
        assert_eq!(extract_minion_id_from_dir("issue-999999-M0ab"), "M0ab");
    }

    #[test]
    fn test_extract_minion_id_bare_id() {
        // If the dir name is already just a minion ID, return it as-is
        assert_eq!(extract_minion_id_from_dir("M0pf"), "M0pf");
    }

    #[test]
    fn test_extract_minion_id_legacy_uppercase() {
        // Legacy IDs used uppercase letters for base36 digits 10-35
        assert_eq!(extract_minion_id_from_dir("issue-42-M00A"), "M00A");
        assert_eq!(extract_minion_id_from_dir("issue-100-MABC"), "MABC");
    }

    #[test]
    fn test_extract_minion_id_no_match_fallback() {
        // If there's no -M pattern, return the full string
        assert_eq!(
            extract_minion_id_from_dir("some-other-dir"),
            "some-other-dir"
        );
    }

    // --- is_expected_fetch_refusal tests ---

    #[test]
    fn test_expected_fetch_refusal_matches() {
        let stderr = "fatal: refusing to fetch into branch 'refs/heads/minion/issue-42-M001' checked out at '/Users/dev/.gru/work/owner/repo/minion/issue-42-M001/checkout'\n";
        assert!(is_expected_fetch_refusal(stderr));
    }

    #[test]
    fn test_expected_fetch_refusal_partial_match_not_suppressed() {
        // Only "refusing to fetch" without "checked out at" should not be suppressed
        assert!(!is_expected_fetch_refusal(
            "fatal: refusing to fetch into branch 'refs/heads/main'"
        ));
    }

    #[test]
    fn test_expected_fetch_refusal_unrelated_error() {
        assert!(!is_expected_fetch_refusal(
            "fatal: could not read from remote repository"
        ));
    }

    #[test]
    fn test_expected_fetch_refusal_empty() {
        assert!(!is_expected_fetch_refusal(""));
    }

    // --- count_dirty_files tests ---

    #[test]
    fn test_count_dirty_files_mixed() {
        let porcelain = " M src/main.rs\n?? new_file.txt\n M src/lib.rs\n";
        let summary = count_dirty_files(porcelain);
        assert_eq!(summary.modified, 2);
        assert_eq!(summary.untracked, 1);
        assert_eq!(format!("{}", summary), "2 modified, 1 untracked");
    }

    #[test]
    fn test_count_dirty_files_only_untracked() {
        let porcelain = "?? file1.txt\n?? file2.txt\n";
        let summary = count_dirty_files(porcelain);
        assert_eq!(summary.modified, 0);
        assert_eq!(summary.untracked, 2);
        assert_eq!(format!("{}", summary), "2 untracked");
    }

    #[test]
    fn test_count_dirty_files_empty() {
        let summary = count_dirty_files("");
        assert_eq!(summary.modified, 0);
        assert_eq!(summary.untracked, 0);
        assert_eq!(format!("{}", summary), "no changes");
    }

    // --- shorten_path tests ---

    #[test]
    fn test_shorten_path_with_home() {
        if let Some(home) = dirs::home_dir() {
            let full = home.join("some/path");
            assert_eq!(shorten_path(&full), "~/some/path");
        }
    }

    #[test]
    fn test_shorten_path_no_home_prefix() {
        let path = Path::new("/tmp/some/path");
        assert_eq!(shorten_path(path), "/tmp/some/path");
    }

    #[test]
    fn test_classify_orphan_path_outside_workspace() {
        let work = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        assert!(matches!(
            classify_orphan_path(outside.path(), &work_dir),
            OrphanDirAction::OutsideWorkspace
        ));
        // Directory must be untouched by classification
        assert!(outside.path().exists());
    }

    #[test]
    fn test_classify_orphan_path_inside_workspace() {
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let minion_dir = work_dir.join("owner/repo/minion/issue-1-M001");
        std::fs::create_dir_all(&minion_dir).unwrap();
        match classify_orphan_path(&minion_dir, &work_dir) {
            OrphanDirAction::Remove(p) => assert_eq!(p, minion_dir),
            other => panic!("expected Remove, got {:?}", other),
        }
    }

    #[test]
    fn test_classify_orphan_path_traversal_is_outside() {
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        std::fs::create_dir_all(work_dir.join("a")).unwrap();
        // "work/a/../.." resolves to the parent of work_dir
        let sneaky = work_dir.join("a").join("..").join("..");
        assert!(matches!(
            classify_orphan_path(&sneaky, &work_dir),
            OrphanDirAction::OutsideWorkspace
        ));
    }

    #[test]
    fn test_classify_orphan_path_missing() {
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        assert!(matches!(
            classify_orphan_path(&work_dir.join("gone"), &work_dir),
            OrphanDirAction::Missing
        ));
    }

    #[test]
    fn test_classify_orphan_path_work_dir_itself_not_removed() {
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        assert!(matches!(
            classify_orphan_path(&work_dir, &work_dir),
            OrphanDirAction::WorkDirItself
        ));
    }

    #[tokio::test]
    async fn test_clean_orphans_outside_workspace_registry_only() {
        let work = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let inside = work_dir.join("owner/repo/minion/issue-2-M002");
        std::fs::create_dir_all(&inside).unwrap();

        let orphans = vec![
            ("M001".to_string(), outside.path().to_path_buf()),
            ("M002".to_string(), inside.clone()),
            ("M003".to_string(), work_dir.join("missing")),
        ];
        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
            .await
            .unwrap();

        assert_eq!(outcome.registry_ids, vec!["M001", "M002", "M003"]);
        assert_eq!(outcome.removed, 3);
        assert_eq!(outcome.failed, 0);
        assert!(outside.path().exists(), "outside dir must be left in place");
        assert!(!inside.exists(), "inside dir should be removed");
    }

    /// Lock acquirer backed by a temp state dir instead of ~/.gru/state.
    fn locker(state: &Path) -> impl Fn(&str) -> Option<crate::minion_lock::MinionLock> + '_ {
        move |id| crate::minion_lock::MinionLock::try_acquire_in_dir(state, id).ok()
    }

    /// Create a git repo at `dir` with one committed file.
    fn init_repo_with_commit(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {:?} failed: {:?}", args, out);
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("main.rs"), "fn main() {}\n").unwrap();
        git(&["add", "main.rs"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "init",
        ]);
    }

    #[tokio::test]
    async fn test_clean_orphans_skips_dirty_checkout_without_force() {
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let minion_dir = work_dir.join("owner/repo/minion/issue-1-M001");
        let checkout = minion_dir.join("checkout");
        init_repo_with_commit(&checkout);
        std::fs::write(checkout.join("main.rs"), "fn main() { todo!() }\n").unwrap();

        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        // Registry may store either the checkout or the minion dir; both are protected.
        for path in [checkout.clone(), minion_dir.clone()] {
            let orphans = vec![("M001".to_string(), path)];
            let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
            let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
                .await
                .unwrap();
            assert_eq!(outcome.skipped_dirty, 1);
            assert_eq!(outcome.removed, 0);
            assert!(outcome.registry_ids.is_empty());
            assert!(checkout.join("main.rs").exists(), "dirty work must survive");
        }

        // With --force the directory is removed.
        let orphans = vec![("M001".to_string(), checkout.clone())];
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let outcome = clean_orphans(&orphans, &work_dir, true, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.removed, 1);
        assert!(!checkout.exists());
    }

    #[tokio::test]
    async fn test_clean_orphans_removes_clean_checkout() {
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let checkout = work_dir.join("owner/repo/minion/issue-1-M001/checkout");
        init_repo_with_commit(&checkout);

        let orphans = vec![("M001".to_string(), checkout.clone())];
        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.removed, 1);
        assert!(!checkout.exists());
    }

    #[tokio::test]
    async fn test_clean_orphans_never_touches_running_minion() {
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let dir = work_dir.join("owner/repo/minion/issue-1-M001");
        std::fs::create_dir_all(&dir).unwrap();

        let orphans = vec![("M001".to_string(), dir.clone())];
        let state = tempfile::tempdir().unwrap();
        // The running minion holds its lock.
        let _running =
            crate::minion_lock::MinionLock::try_acquire_in_dir(state.path(), "M001").unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        // Even with --force, a running minion is left alone.
        let outcome = clean_orphans(&orphans, &work_dir, true, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.skipped_active, 1);
        assert_eq!(outcome.removed, 0);
        assert!(outcome.registry_ids.is_empty());
        assert!(dir.exists());
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed: {:?}", args, out);
    }

    /// Workspace with a bare repo and one minion worktree at
    /// `work/owner/repo/minion/issue-1-M001/checkout`. Returns the workspace,
    /// the scan entry, and the minion dir.
    fn setup_minion_worktree(
        root: &Path,
    ) -> (workspace::Workspace, worktree_scanner::Worktree, PathBuf) {
        let ws = workspace::Workspace::new_with_root(root.to_path_buf()).unwrap();
        let src = root.join("src");
        init_repo_with_commit(&src);
        let bare = ws.repos().join("owner/repo.git");
        std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
        run_git(
            root,
            &[
                "clone",
                "-q",
                "--bare",
                src.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        let minion_dir = ws.work().join("owner/repo/minion/issue-1-M001");
        let checkout = minion_dir.join("checkout");
        std::fs::create_dir_all(&minion_dir).unwrap();
        std::fs::write(minion_dir.join("events.jsonl"), "{}\n").unwrap();
        run_git(
            &bare,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "minion/issue-1-M001",
                checkout.to_str().unwrap(),
            ],
        );
        let wt = worktree_scanner::Worktree {
            path: checkout,
            branch: "minion/issue-1-M001".to_string(),
            repo: "owner/repo".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: bare,
            pr_number: None,
            registry_issue: None,
        };
        (ws, wt, minion_dir)
    }

    fn scan_of(wt: worktree_scanner::Worktree) -> ScanResult {
        scan_with(vec![(wt, worktree_scanner::WorktreeStatus::RemoteDeleted)])
    }

    fn scan_with(
        cleanable: Vec<(worktree_scanner::Worktree, worktree_scanner::WorktreeStatus)>,
    ) -> ScanResult {
        ScanResult {
            cleanable,
            skipped_active_minions: Vec::new(),
            skipped_open_prs: Vec::new(),
            kept: Vec::new(),
            minion_prs: HashMap::new(),
            orphaned_minions: Vec::new(),
            unlisted_worktrees: Vec::new(),
            stale_bare_repos: HashMap::new(),
            ended_pr_questions: HashSet::new(),
            alive_ids: HashSet::new(),
        }
    }

    #[tokio::test]
    async fn test_remove_worktrees_keeps_branch_with_unpushed_commits() {
        for force in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
            let checkout = wt.path.clone();
            let bare = wt.bare_repo_path.clone();
            let branch = wt.branch.clone();
            std::fs::write(checkout.join("work.rs"), "// unpushed\n").unwrap();
            run_git(&checkout, &["add", "work.rs"]);
            run_git(
                &checkout,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "-q",
                    "-m",
                    "unpushed work",
                ],
            );

            let state = tempfile::tempdir().unwrap();
            let acquire = locker(state.path());
            let code = remove_worktrees(
                &ws,
                &scan_of(wt),
                force,
                Vec::new(),
                &acquire,
                None,
                Some(state.path()),
            )
            .await
            .unwrap();
            assert_eq!(code, 0);
            let branch_exists = std::process::Command::new("git")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .arg("-C")
                .arg(&bare)
                .args(["rev-parse", "--verify", "--quiet"])
                .arg(format!("refs/heads/{}", branch))
                .status()
                .unwrap()
                .success();
            if force {
                assert!(!branch_exists, "--force removes the branch");
                assert!(!minion_dir.exists());
            } else {
                assert!(branch_exists, "unpushed commits must survive");
                assert!(checkout.exists(), "worktree kept with its branch");
            }
        }
    }

    /// Commit in `checkout`, then make the commit reachable from `via`:
    /// "branch" (another local branch) or "remote" (a remote-tracking ref).
    #[tokio::test]
    async fn test_remove_worktrees_keeps_entry_of_minion_elsewhere() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
        let elsewhere = ws.work().join("owner/repo/minion/issue-2-M009");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let state = tempfile::tempdir().unwrap();
        let load = || crate::minion_registry::MinionRegistry::load(Some(state.path())).unwrap();
        // The directory is named after M001, but is M002's.
        for (id, dir) in [("M001", &elsewhere), ("M002", &minion_dir)] {
            let mut info = crate::minion_registry::test_support::minion_info();
            info.worktree = dir.clone();
            info.mode = crate::minion_registry::MinionMode::Stopped;
            load().register(id.to_string(), info).unwrap();
        }
        let acquire = locker(state.path());
        let owners = registry_owners(load().list());
        let dir = Some(state.path());
        remove_worktrees(&ws, &scan_of(wt), false, owners, &acquire, None, dir)
            .await
            .unwrap();
        assert!(!minion_dir.exists());
        let ids: Vec<_> = load().list().into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, ["M001"]);
    }

    #[tokio::test]
    async fn test_remove_worktrees_cleans_branch_preserved_elsewhere() {
        for via in ["branch", "remote"] {
            let root = tempfile::tempdir().unwrap();
            let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
            let checkout = wt.path.clone();
            let bare = wt.bare_repo_path.clone();
            std::fs::write(checkout.join("work.rs"), "// work\n").unwrap();
            run_git(&checkout, &["add", "work.rs"]);
            run_git(
                &checkout,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "-q",
                    "-m",
                    "work",
                ],
            );
            let target = if via == "branch" {
                "refs/heads/merged-elsewhere"
            } else {
                "refs/remotes/origin/other-branch"
            };
            run_git(
                &bare,
                &["update-ref", target, "refs/heads/minion/issue-1-M001"],
            );

            let state = tempfile::tempdir().unwrap();
            let acquire = locker(state.path());
            let code = remove_worktrees(
                &ws,
                &scan_of(wt),
                false,
                Vec::new(),
                &acquire,
                None,
                Some(state.path()),
            )
            .await
            .unwrap();
            assert_eq!(code, 0);
            assert!(!checkout.exists(), "{via}: worktree should be cleaned");
            assert!(!minion_dir.exists(), "{via}: minion dir should be cleaned");
        }
    }

    #[tokio::test]
    async fn test_remove_worktrees_keeps_branch_when_unpreserved_check_fails() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
        let checkout = wt.path.clone();
        let bare = wt.bare_repo_path.clone();
        // A ref pointing at a missing object makes `rev-list --branches` fail.
        std::fs::write(
            bare.join("refs/heads/broken"),
            "1111111111111111111111111111111111111111\n",
        )
        .unwrap();

        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let code = remove_worktrees(
            &ws,
            &scan_of(wt),
            false,
            Vec::new(),
            &acquire,
            None,
            Some(state.path()),
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        assert!(checkout.exists(), "unverifiable branch must be kept");
        assert!(minion_dir.exists());
    }

    fn commit_file(checkout: &Path, name: &str) {
        std::fs::write(checkout.join(name), "// work\n").unwrap();
        run_git(checkout, &["add", name]);
        run_git(
            checkout,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "work",
            ],
        );
    }

    async fn clean_one(ws: &workspace::Workspace, scan: ScanResult, state: &Path) {
        clean_with_pr_heads(ws, scan, state, Ok(Vec::new())).await;
    }

    #[tokio::test]
    async fn test_remove_worktrees_ignores_stale_own_tracking_ref_when_remote_deleted() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, _minion_dir) = setup_minion_worktree(root.path());
        let checkout = wt.path.clone();
        commit_file(&checkout, "work.rs");
        run_git(
            &wt.bare_repo_path,
            &[
                "update-ref",
                "refs/remotes/origin/minion/issue-1-M001",
                "refs/heads/minion/issue-1-M001",
            ],
        );
        let state = tempfile::tempdir().unwrap();
        // RemoteDeleted: the tracking ref is stale and must not count.
        clean_one(&ws, scan_of(wt), state.path()).await;
        assert!(checkout.exists(), "stale tracking ref is not preservation");
    }

    /// Run `remove_worktrees_with` (no force) using fake merged-PR heads and no
    /// open PRs.
    async fn clean_with_pr_heads(
        ws: &workspace::Workspace,
        scan: ScanResult,
        state: &Path,
        heads: Result<Vec<String>, String>,
    ) {
        let acquire = locker(state);
        let fake = move |_: &worktree_scanner::Worktree| {
            let heads = heads.clone();
            Box::pin(async move { heads.map_err(|e| anyhow::anyhow!(e)) })
                as std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<String>>> + Send>>
        };
        let code = remove_worktrees_with(
            ws,
            &scan,
            false,
            Vec::new(),
            &acquire,
            None,
            Some(state),
            &fake,
            |_, _| Box::pin(async { Ok(false) }),
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
    }

    /// Commits `lib`, a submodule, to a Minion's worktree. Returns its checkout.
    fn add_submodule(root: &Path, checkout: &Path) -> PathBuf {
        let source = root.join("lib");
        init_repo_with_commit(&source);
        let allow = "protocol.file.allow=always";
        let source = source.to_str().unwrap();
        let add = ["-c", allow, "submodule", "--quiet", "add", source, "lib"];
        run_git(checkout, &add);
        commit_file(checkout, "work.rs");
        checkout.join("lib")
    }

    /// Issue #1093.
    #[tokio::test]
    async fn test_remove_worktrees_with_submodules() {
        for dropped in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
            let checkout = wt.path.clone();
            let bare = wt.bare_repo_path.clone();
            let lib = add_submodule(root.path(), &checkout);
            run_git(&lib, &["checkout", "-q", "-b", "side"]);
            commit_file(&lib, "side.rs");
            run_git(&lib, &["checkout", "-q", "main"]);
            if dropped {
                run_git(&checkout, &["rm", "-q", "lib"]);
                commit_file(&checkout, "dropped.rs");
            }
            let tip = branch_tip(&bare, &wt.branch);
            let state = tempfile::tempdir().unwrap();
            let clean = || async {
                let status = worktree_scanner::WorktreeStatus::PrMerged;
                let scan = scan_with(vec![(wt.clone(), status)]);
                clean_with_pr_heads(&ws, scan, state.path(), Ok(vec![tip.clone()])).await;
            };
            clean().await;
            assert!(checkout.join("work.rs").exists(), "unpushed commit");
            assert!(ref_exists(&bare, "refs/heads/minion/issue-1-M001"));

            let repo = bare.join("worktrees/checkout/modules/lib");
            let push = ["--git-dir=.", "--work-tree=.", "push", "-q", "origin"];
            run_git(&repo, &[&push[..], &["side"]].concat());
            if !dropped {
                std::fs::write(lib.join("new.rs"), "").unwrap();
                clean().await;
                assert!(lib.join("new.rs").exists(), "untracked file");
                std::fs::remove_file(lib.join("new.rs")).unwrap();
            }
            clean().await;
            assert!(!minion_dir.exists() && !repo.exists());
            assert!(!ref_exists(&bare, "refs/heads/minion/issue-1-M001"));
        }
    }

    #[tokio::test]
    async fn test_remove_worktrees_keeps_unlisted_nested_repository() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
        let nested = wt.path.join("app");
        init_repo_with_commit(&nested);
        run_git(&wt.path, &["add", "app"]);
        commit_file(&wt.path, "work.rs");
        let tip = branch_tip(&wt.bare_repo_path, &wt.branch);
        let state = tempfile::tempdir().unwrap();
        let scan = || {
            let status = worktree_scanner::WorktreeStatus::PrMerged;
            scan_with(vec![(wt.clone(), status)])
        };
        clean_with_pr_heads(&ws, scan(), state.path(), Ok(vec![tip])).await;
        assert!(nested.join("main.rs").exists());

        let acquire = locker(state.path());
        let registry = Some(state.path());
        let code = remove_worktrees(&ws, &scan(), true, Vec::new(), &acquire, None, registry)
            .await
            .unwrap();
        assert_eq!(code, 0);
        assert!(!minion_dir.exists(), "--force removes it");
    }

    /// Removes the worktree of a merged Minion as `gru clean` does.
    async fn remove_merged(
        ws: &workspace::Workspace,
        wt: &worktree_scanner::Worktree,
        state: &Path,
    ) -> Removal {
        let tip = branch_tip(&wt.bare_repo_path, &wt.branch);
        let heads = move |_: &worktree_scanner::Worktree| {
            let heads = vec![tip.clone()];
            Box::pin(async move { Ok(heads) })
                as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>
        };
        let acquire = locker(state);
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let options = RemoveOptions {
            force: false,
            pr_question_ended: false,
            unattended: false,
            registry_dir: None,
            minion_prs: &[],
            pr_heads: &heads,
            open_pr: |_, _| Box::pin(async { Ok(false) }),
            before_removal: None,
        };
        let status = worktree_scanner::WorktreeStatus::PrMerged;
        let work_dir = canonical_work_dir(ws);
        remove_worktree(wt, &status, &work_dir, state, &mut claims, options)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn test_removal_note_is_only_for_ephemeral_files() {
        for (file, note) in [
            (None, ""),
            (Some("run.log"), " (auto-forced for ephemeral files)"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
            add_submodule(root.path(), &wt.path);
            if let Some(file) = file {
                std::fs::write(wt.path.join(file), "").unwrap();
            }
            let state = tempfile::tempdir().unwrap();
            let removal = remove_merged(&ws, &wt, state.path()).await;
            assert!(matches!(removal, Removal::Removed { mode, .. } if mode == note));
            assert!(!minion_dir.exists());
        }
    }

    /// Like [`remove_merged`], but runs `change` while the removal waits for the
    /// clean barrier.
    async fn remove_merged_during(
        ws: &workspace::Workspace,
        wt: &worktree_scanner::Worktree,
        change: impl FnOnce(),
    ) -> Removal {
        let state = tempfile::tempdir().unwrap();
        let barrier = crate::minion_lock::CleanBarrier::enter_startup_in_dir(state.path());
        let barrier = barrier.unwrap();
        let change = async {
            // By then, the removal likely waits. If not, the first check finds this.
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            change();
            drop(barrier);
        };
        tokio::join!(remove_merged(ws, wt, state.path()), change).0
    }

    /// git finds changes itself right before it deletes, but not if forced.
    #[tokio::test]
    async fn test_submodules_are_checked_again_after_the_barrier() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, _) = setup_minion_worktree(root.path());
        let lib = add_submodule(root.path(), &wt.path);
        let removal = remove_merged_during(&ws, &wt, || {
            commit_file(&lib, "late.rs");
            run_git(&lib, &["checkout", "-q", "-b", "late"]);
            run_git(&lib, &["checkout", "-q", "main"]);
            run_git(&lib, &["reset", "-q", "--hard", "HEAD~1"]);
        });
        let Removal::Unpushed(reason) = removal.await else {
            panic!("should be kept");
        };
        assert!(reason.contains("submodule lib has commits"), "{reason}");
        assert!(lib.join("main.rs").exists());
    }

    #[tokio::test]
    async fn test_ephemeral_files_are_checked_again_after_the_barrier() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, _) = setup_minion_worktree(root.path());
        std::fs::write(wt.path.join("run.log"), "").unwrap();
        let file = wt.path.join("main.rs");
        let removal = remove_merged_during(&ws, &wt, || std::fs::write(&file, "late").unwrap());
        assert!(matches!(removal.await, Removal::Dirty(Some(_))));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "late");
    }

    /// The first check finds only an ephemeral file.
    #[tokio::test]
    async fn test_submodule_initialized_during_the_wait_is_checked() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, _) = setup_minion_worktree(root.path());
        let lib = add_submodule(root.path(), &wt.path);
        run_git(&wt.path, &["submodule", "--quiet", "deinit", "lib"]);
        let modules = wt.bare_repo_path.join("worktrees/checkout/modules");
        std::fs::remove_dir_all(&modules).unwrap();
        std::fs::write(wt.path.join("run.log"), "").unwrap();
        assert!(!submodules::check(&wt.path).await.unwrap());
        let removal = remove_merged_during(&ws, &wt, || {
            let allow = "protocol.file.allow=always";
            let update = ["-c", allow, "submodule", "--quiet", "update", "--init"];
            run_git(&wt.path, &update);
            run_git(&lib, &["checkout", "-q", "-b", "side"]);
            commit_file(&lib, "side.rs");
            run_git(&lib, &["checkout", "-q", "--detach", "HEAD~1"]);
        });
        let Removal::Unpushed(reason) = removal.await else {
            panic!("should be kept");
        };
        assert!(reason.contains("submodule lib has commits"), "{reason}");
        assert!(modules.join("lib").exists());
    }

    #[tokio::test]
    async fn test_checkout_status_names_what_keeps_the_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (_ws, wt, _) = setup_minion_worktree(root.path());
        let lib = add_submodule(root.path(), &wt.path);
        assert_eq!(checkout_status(&wt.path).await, "clean");
        let log = wt.path.join("run.log");
        std::fs::write(&log, "").unwrap();
        let ephemeral = "dirty (ephemeral files only - will auto-force)";
        assert_eq!(checkout_status(&wt.path).await, ephemeral);

        // Whether there are ephemeral files or not.
        run_git(&lib, &["checkout", "-q", "-b", "side"]);
        commit_file(&lib, "side.rs");
        run_git(&lib, &["checkout", "-q", "main"]);
        let unpushed = "submodule lib has commits that aren't on any remote-tracking branch \
                        (requires --force)";
        assert_eq!(checkout_status(&wt.path).await, unpushed);
        std::fs::remove_file(&log).unwrap();
        assert_eq!(checkout_status(&wt.path).await, unpushed);

        std::fs::write(wt.path.join("main.rs"), "changed").unwrap();
        let dirty = "dirty (1 modified - requires --force)";
        assert_eq!(checkout_status(&wt.path).await, dirty);
        std::fs::remove_file(wt.path.join(".git")).unwrap();
        let unknown = "unknown (unable to check)";
        assert_eq!(checkout_status(&wt.path).await, unknown);
    }

    fn branch_tip(bare: &Path, branch: &str) -> String {
        let out = std::process::Command::new("git")
            .env_remove("GIT_DIR")
            .arg("-C")
            .arg(bare)
            .args(["rev-parse", &format!("refs/heads/{}", branch)])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[tokio::test]
    async fn test_remove_worktrees_cleans_pr_merged_when_pr_head_covers_tip() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
        // Squash-merged work: commits are unreachable from any other ref.
        commit_file(&wt.path, "work.rs");
        let tip = branch_tip(&wt.bare_repo_path, &wt.branch);
        let checkout = wt.path.clone();
        let state = tempfile::tempdir().unwrap();
        clean_with_pr_heads(
            &ws,
            scan_with(vec![(wt, worktree_scanner::WorktreeStatus::PrMerged)]),
            state.path(),
            Ok(vec![tip]),
        )
        .await;
        assert!(!checkout.exists());
        assert!(!minion_dir.exists());
    }

    #[tokio::test]
    async fn test_remove_worktrees_keeps_pr_merged_branch_with_newer_commits() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, _minion_dir) = setup_minion_worktree(root.path());
        commit_file(&wt.path, "merged.rs");
        let merged_head = branch_tip(&wt.bare_repo_path, &wt.branch);
        // Work added after the PR's head: not covered by the merge.
        commit_file(&wt.path, "after.rs");
        let checkout = wt.path.clone();
        let state = tempfile::tempdir().unwrap();
        clean_with_pr_heads(
            &ws,
            scan_with(vec![(wt, worktree_scanner::WorktreeStatus::PrMerged)]),
            state.path(),
            Ok(vec![merged_head]),
        )
        .await;
        assert!(checkout.exists(), "newer unpushed commits must be kept");
    }

    #[tokio::test]
    async fn test_remove_worktrees_keeps_pr_merged_branch_when_heads_unavailable() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, _minion_dir) = setup_minion_worktree(root.path());
        commit_file(&wt.path, "work.rs");
        let checkout = wt.path.clone();
        let state = tempfile::tempdir().unwrap();
        clean_with_pr_heads(
            &ws,
            scan_with(vec![(wt, worktree_scanner::WorktreeStatus::PrMerged)]),
            state.path(),
            Err("gh unavailable".to_string()),
        )
        .await;
        assert!(checkout.exists());
    }

    #[tokio::test]
    async fn test_remove_worktrees_checks_merged_status_for_new_commits() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, _minion_dir) = setup_minion_worktree(root.path());
        // Scanned as Merged (no new work), then the minion committed.
        commit_file(&wt.path, "late.rs");
        let checkout = wt.path.clone();
        let state = tempfile::tempdir().unwrap();
        clean_one(
            &ws,
            scan_with(vec![(wt, worktree_scanner::WorktreeStatus::Merged)]),
            state.path(),
        )
        .await;
        assert!(
            checkout.exists(),
            "stale Merged status must not bypass the guard"
        );
    }

    #[tokio::test]
    async fn test_remove_worktrees_trusts_other_remote_tracking_ref_when_remote_deleted() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, _minion_dir) = setup_minion_worktree(root.path());
        commit_file(&wt.path, "work.rs");
        let checkout = wt.path.clone();
        run_git(
            &wt.bare_repo_path,
            &[
                "update-ref",
                "refs/remotes/backup/minion/issue-1-M001",
                "refs/heads/minion/issue-1-M001",
            ],
        );
        let state = tempfile::tempdir().unwrap();
        // Origin lacks the branch, but a backup remote still has it.
        clean_one(&ws, scan_of(wt), state.path()).await;
        assert!(!checkout.exists());
    }

    #[tokio::test]
    async fn test_remove_worktrees_skips_when_repo_cleanup_lock_held() {
        use fs2::FileExt;
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, _minion_dir) = setup_minion_worktree(root.path());
        let checkout = wt.path.clone();
        let lock = std::fs::File::create(wt.bare_repo_path.join("gru-clean.lock")).unwrap();
        lock.lock_exclusive().unwrap();
        let state = tempfile::tempdir().unwrap();
        clean_one(
            &ws,
            scan_with(vec![(wt, worktree_scanner::WorktreeStatus::Merged)]),
            state.path(),
        )
        .await;
        assert!(
            checkout.exists(),
            "must not clean while another cleanup runs"
        );
    }

    /// Two branches share one unpushed tip. Each is only "preserved" by the
    /// other, so cleaning both in one run must keep the last one.
    #[tokio::test]
    async fn test_remove_worktrees_keeps_last_branch_sharing_unpushed_tip() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt_a, _dir_a) = setup_minion_worktree(root.path());
        commit_file(&wt_a.path, "work.rs");
        let bare = wt_a.bare_repo_path.clone();
        let checkout_b = ws.work().join("owner/repo/minion/issue-2-M002/checkout");
        std::fs::create_dir_all(checkout_b.parent().unwrap()).unwrap();
        run_git(
            &bare,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "minion/issue-2-M002",
                checkout_b.to_str().unwrap(),
                "minion/issue-1-M001",
            ],
        );
        let wt_b = worktree_scanner::Worktree {
            path: checkout_b.clone(),
            branch: "minion/issue-2-M002".to_string(),
            repo: "owner/repo".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: bare.clone(),
            pr_number: None,
            registry_issue: None,
        };
        let checkout_a = wt_a.path.clone();
        let state = tempfile::tempdir().unwrap();
        clean_one(
            &ws,
            scan_with(vec![
                (wt_a, worktree_scanner::WorktreeStatus::MinionStopped),
                (wt_b, worktree_scanner::WorktreeStatus::MinionStopped),
            ]),
            state.path(),
        )
        .await;
        assert!(!checkout_a.exists(), "first is preserved by the second");
        assert!(checkout_b.exists(), "last holder of the commit is kept");
    }

    fn ref_exists(bare: &Path, r: &str) -> bool {
        std::process::Command::new("git")
            .env_remove("GIT_DIR")
            .arg("-C")
            .arg(bare)
            .args(["rev-parse", "--verify", "--quiet", r])
            .output()
            .unwrap()
            .status
            .success()
    }

    #[tokio::test]
    async fn test_delete_branch_if_unchanged_keeps_branch_whose_tip_moved() {
        let root = tempfile::tempdir().unwrap();
        let (_ws, wt, _dir) = setup_minion_worktree(root.path());
        let checked = branch_tip(&wt.bare_repo_path, &wt.branch);
        // A commit lands after the check (plain git, no gru lock involved).
        commit_file(&wt.path, "late.rs");
        remove_worktree_dir(&wt);
        let deleted =
            delete_branch_if_unchanged(&wt.bare_repo_path, &wt.branch, &checked, false, false)
                .await
                .unwrap();
        assert!(!deleted);
        assert!(ref_exists(
            &wt.bare_repo_path,
            "refs/heads/minion/issue-1-M001"
        ));
    }

    #[tokio::test]
    async fn test_delete_branch_if_unchanged_restores_when_preserving_ref_vanished() {
        let root = tempfile::tempdir().unwrap();
        let (_ws, wt, _dir) = setup_minion_worktree(root.path());
        commit_file(&wt.path, "work.rs");
        let tip = branch_tip(&wt.bare_repo_path, &wt.branch);
        remove_worktree_dir(&wt);
        // The check saw no other ref holding the tip (simulates a preserving
        // ref moved by a force-fetch after the check).
        let deleted = delete_branch_if_unchanged(&wt.bare_repo_path, &wt.branch, &tip, true, false)
            .await
            .unwrap();
        assert!(!deleted);
        assert_eq!(branch_tip(&wt.bare_repo_path, &wt.branch), tip);
    }

    #[tokio::test]
    async fn test_delete_branch_if_unchanged_deletes_when_still_preserved() {
        let root = tempfile::tempdir().unwrap();
        let (_ws, wt, _dir) = setup_minion_worktree(root.path());
        commit_file(&wt.path, "work.rs");
        let tip = branch_tip(&wt.bare_repo_path, &wt.branch);
        run_git(
            &wt.bare_repo_path,
            &["update-ref", "refs/heads/other", &tip],
        );
        remove_worktree_dir(&wt);
        let deleted = delete_branch_if_unchanged(&wt.bare_repo_path, &wt.branch, &tip, true, false)
            .await
            .unwrap();
        assert!(deleted);
        assert!(!ref_exists(
            &wt.bare_repo_path,
            "refs/heads/minion/issue-1-M001"
        ));
    }

    fn remove_worktree_dir(wt: &worktree_scanner::Worktree) {
        run_git(
            &wt.bare_repo_path,
            &["worktree", "remove", "--force", wt.path.to_str().unwrap()],
        );
    }

    #[tokio::test]
    async fn test_delete_branch_if_unchanged_keeps_branch_checked_out_elsewhere() {
        let root = tempfile::tempdir().unwrap();
        let (_ws, wt, _dir) = setup_minion_worktree(root.path());
        commit_file(&wt.path, "work.rs");
        let tip = branch_tip(&wt.bare_repo_path, &wt.branch);
        run_git(
            &wt.bare_repo_path,
            &["update-ref", "refs/heads/other", &tip],
        );
        // This worktree is still live and owns the branch.
        let deleted = delete_branch_if_unchanged(&wt.bare_repo_path, &wt.branch, &tip, true, false)
            .await
            .unwrap();
        assert!(!deleted);
        assert!(ref_exists(
            &wt.bare_repo_path,
            "refs/heads/minion/issue-1-M001"
        ));
    }

    #[tokio::test]
    async fn test_remove_worktrees_ignores_symbolic_alias_of_stale_tracking_ref() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, _minion_dir) = setup_minion_worktree(root.path());
        commit_file(&wt.path, "work.rs");
        let checkout = wt.path.clone();
        let bare = wt.bare_repo_path.clone();
        run_git(
            &bare,
            &[
                "update-ref",
                "refs/remotes/origin/minion/issue-1-M001",
                "refs/heads/minion/issue-1-M001",
            ],
        );
        run_git(
            &bare,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/minion/issue-1-M001",
            ],
        );
        let state = tempfile::tempdir().unwrap();
        clean_one(&ws, scan_of(wt), state.path()).await;
        assert!(
            checkout.exists(),
            "alias of a stale ref is not preservation"
        );
    }

    #[tokio::test]
    async fn test_remove_worktrees_retains_metadata_when_branch_kept() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
        commit_file(&wt.path, "work.rs");
        let bare = wt.bare_repo_path.clone();
        let tip = branch_tip(&bare, &wt.branch);
        run_git(&bare, &["update-ref", "refs/heads/other", &tip]);
        // A second worktree also has the branch checked out, so deleting it is refused.
        let other = root.path().join("other-checkout");
        run_git(
            &bare,
            &[
                "worktree",
                "add",
                "-q",
                "--force",
                other.to_str().unwrap(),
                &wt.branch,
            ],
        );
        let checkout = wt.path.clone();
        let state = tempfile::tempdir().unwrap();
        clean_one(&ws, scan_of(wt), state.path()).await;
        assert!(!checkout.exists(), "worktree itself is removed");
        assert!(
            ref_exists(&bare, "refs/heads/minion/issue-1-M001"),
            "branch kept"
        );
        assert!(
            minion_dir.join("events.jsonl").exists(),
            "metadata must be retained while the branch is kept"
        );
    }

    #[tokio::test]
    async fn test_remove_worktrees_skips_dirty_without_force() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
        let checkout = wt.path.clone();
        std::fs::write(checkout.join("main.rs"), "fn main() { todo!() }\n").unwrap();
        std::fs::write(checkout.join("new.rs"), "// new\n").unwrap();

        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let code = remove_worktrees(
            &ws,
            &scan_of(wt),
            false,
            Vec::new(),
            &acquire,
            None,
            Some(state.path()),
        )
        .await
        .unwrap();
        assert_eq!(code, 0, "a dirty skip is not a failure");
        assert!(checkout.join("new.rs").exists(), "dirty work must survive");
        assert!(minion_dir.join("events.jsonl").exists(), "minion dir kept");
    }

    #[tokio::test]
    async fn test_remove_worktrees_never_removes_running_minion() {
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
        let checkout = wt.path.clone();

        let state = tempfile::tempdir().unwrap();
        let _running =
            crate::minion_lock::MinionLock::try_acquire_in_dir(state.path(), "M001").unwrap();
        let acquire = locker(state.path());
        // Clean worktree and --force: still protected because the lock is held.
        let code = remove_worktrees(
            &ws,
            &scan_of(wt),
            true,
            Vec::new(),
            &acquire,
            None,
            Some(state.path()),
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        assert!(checkout.join("main.rs").exists());
        assert!(minion_dir.join("events.jsonl").exists());
    }

    #[tokio::test]
    async fn test_remove_worktrees_reclaims_shared_owner_after_skip() {
        // A stopped owner (M0sh) overlaps two cleanable worktrees. The first is
        // dirty and skipped, which releases M0sh's lock; the second must
        // re-acquire it and still be removed, and the lock is released at the end.
        let root = tempfile::tempdir().unwrap();
        let (ws, wt1, _) = setup_minion_worktree(root.path());
        std::fs::write(wt1.path.join("main.rs"), "changed\n").unwrap();
        let checkout2 = ws.work().join("owner/repo/minion/issue-2-M002/checkout");
        std::fs::create_dir_all(checkout2.parent().unwrap()).unwrap();
        run_git(
            &wt1.bare_repo_path,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "minion/issue-2-M002",
                checkout2.to_str().unwrap(),
            ],
        );
        let wt2 = worktree_scanner::Worktree {
            path: checkout2.clone(),
            branch: "minion/issue-2-M002".to_string(),
            ..wt1.clone()
        };
        let checkout1 = wt1.path.clone();
        let owners = vec![RegistryOwner {
            id: "M0sh".to_string(),
            paths: vec![
                checkout1.canonicalize().unwrap(),
                checkout2.canonicalize().unwrap(),
            ],
            run_dir: None,
            pid_alive: false,
            waiting: false,
            pr_question: false,
        }];
        let mut scan = scan_of(wt1);
        scan.cleanable
            .push((wt2, worktree_scanner::WorktreeStatus::RemoteDeleted));

        let state = tempfile::tempdir().unwrap();
        {
            // The registry update goes to this temp state dir, never the user's.
            let mut registry =
                crate::minion_registry::MinionRegistry::load(Some(state.path())).unwrap();
            let mut info = crate::minion_registry::test_support::minion_info();
            info.worktree = checkout2.parent().unwrap().to_path_buf();
            registry.register("M002".to_string(), info).unwrap();
        }
        let acquire = locker(state.path());
        let code = remove_worktrees(
            &ws,
            &scan,
            false,
            owners,
            &acquire,
            None,
            Some(state.path()),
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        assert!(checkout1.join("main.rs").exists(), "dirty worktree kept");
        assert!(!checkout2.exists(), "second worktree removed");
        let registry = crate::minion_registry::MinionRegistry::load(Some(state.path())).unwrap();
        assert!(
            registry.get("M002").is_none(),
            "temp registry entry removed"
        );
        assert!(
            crate::minion_lock::MinionLock::try_acquire_in_dir(state.path(), "M0sh").is_ok(),
            "lock released after cleanup"
        );
    }

    #[tokio::test]
    async fn test_remove_worktrees_checks_other_registry_owners() {
        // A `gru prompt` session registered under its own ID (M0pr) reuses this
        // checkout. Its lock, not the directory-derived M001, must be checked.
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
        let checkout = wt.path.clone();
        let owners = vec![RegistryOwner {
            id: "M0pr".to_string(),
            paths: vec![checkout.canonicalize().unwrap().join("src")],
            run_dir: None,
            pid_alive: false,
            waiting: false,
            pr_question: false,
        }];
        let state = tempfile::tempdir().unwrap();
        let _running =
            crate::minion_lock::MinionLock::try_acquire_in_dir(state.path(), "M0pr").unwrap();
        let acquire = locker(state.path());
        let code = remove_worktrees(
            &ws,
            &scan_of(wt),
            true,
            owners,
            &acquire,
            None,
            Some(state.path()),
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        assert!(checkout.join("main.rs").exists());
        assert!(minion_dir.join("events.jsonl").exists());
    }

    #[tokio::test]
    async fn test_remove_worktrees_skips_owner_started_since_scan() {
        // Lockless owner (prompt session) whose PID came alive after the scan.
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, _minion_dir) = setup_minion_worktree(root.path());
        let checkout = wt.path.clone();
        let owners = vec![RegistryOwner {
            id: "M0pr".to_string(),
            paths: vec![checkout.canonicalize().unwrap()],
            run_dir: None,
            pid_alive: true,
            waiting: false,
            pr_question: false,
        }];
        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let code = remove_worktrees(
            &ws,
            &scan_of(wt),
            true,
            owners,
            &acquire,
            None,
            Some(state.path()),
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        assert!(checkout.join("main.rs").exists());
    }

    fn pr_question() -> crate::minion_registry::PrQuestion {
        crate::minion_registry::PrQuestion {
            n: 1,
            text: "A or B?".to_string(),
            comment_id: Some(1),
            failed_answer: None,
            asked_at: None,
            other_input: false,
        }
    }

    /// Its monitor's time ran out while a question was open on the PR.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_scan_keeps_pr_question_until_pr_ends() {
        use std::os::unix::fs::PermissionsExt;
        let test = "commands::clean::tests::test_scan_keeps_pr_question_until_pr_ends";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        std::env::set_var("PATH", format!("{}:/usr/bin:/bin", home.display()));
        // The issue is closed. `gh pr list` finds no merged and no open PR.
        std::fs::write(
            home.join("gh"),
            r#"#!/bin/sh
case "$*" in
    *pulls/9*)
        [ -f "$HOME/offline" ] && { echo "HTTP 403" >&2; exit 1; }
        echo '{"state":"'$(cat "$HOME/pr")'","merged":false,"mergeable":true,"user":{"login":"me"},"head":{"sha":"abc"},"base":{"ref":"main"},"created_at":"2026-01-01T00:00:00Z","labels":[]}' ;;
    "pr list"*) echo 0 ;;
    *) echo CLOSED ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(home.join("gh"), std::fs::Permissions::from_mode(0o700)).unwrap();
        let (ws, wt, minion_dir) = setup_minion_worktree(&home);
        // On GitHub by name only: fetches stay local.
        let (bare, url) = (&wt.bare_repo_path, "https://github.com/owner/repo.git");
        let local = format!("url.{}.insteadOf", home.join("src").display());
        run_git(bare, &["config", "remote.origin.url", url]);
        run_git(bare, &["config", &local, url]);
        let mut info = crate::minion_registry::test_support::minion_info();
        info.worktree = minion_dir;
        info.repo = "owner/repo".to_string();
        info.pr = Some("9".to_string());
        info.set_phase(crate::minion_registry::OrchestrationPhase::Completed);
        info.pr_question = Some(pr_question());
        with_registry(move |reg| reg.register("M001".to_string(), info))
            .await
            .unwrap();

        std::fs::write(home.join("pr"), "open").unwrap();
        for offline in [true, false] {
            if offline {
                std::fs::write(home.join("offline"), "").unwrap();
            } else {
                std::fs::remove_file(home.join("offline")).unwrap();
            }
            let scan = scan_worktrees(&ws, "main", false).await.unwrap().unwrap();
            assert!(scan.cleanable.is_empty(), "offline: {offline}");
            assert_eq!(scan.skipped_active_minions.len(), 1);
        }

        std::fs::write(home.join("pr"), "closed").unwrap();
        let scan = scan_worktrees(&ws, "main", false).await.unwrap().unwrap();
        assert_eq!(scan.cleanable.len(), 1);
        let path = wt.path.canonicalize().unwrap();
        assert!(scan.ended_pr_questions.contains(&path));
    }

    #[tokio::test]
    async fn test_remove_worktrees_keeps_minion_that_asked_since_scan() {
        use worktree_scanner::WorktreeStatus;
        for (status, on_pr, pr_ended, kept) in [
            (WorktreeStatus::MinionStopped, false, false, true),
            (WorktreeStatus::RemoteDeleted, false, false, true),
            (WorktreeStatus::IssueClosed, false, false, false),
            (WorktreeStatus::PrMerged, false, false, false),
            // The PR may still be open.
            (WorktreeStatus::IssueClosed, true, false, true),
            (WorktreeStatus::IssueClosed, true, true, false),
            (WorktreeStatus::MinionStopped, true, true, false),
            (WorktreeStatus::PrMerged, true, false, false),
        ] {
            let root = tempfile::tempdir().unwrap();
            let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
            let checkout = wt.path.clone();
            let mut info = crate::minion_registry::test_support::minion_info();
            info.worktree = minion_dir;
            // The scan saw a stopped Minion; the re-read registry a waiting one.
            if on_pr {
                info.pr = Some("9".to_string());
                info.set_phase(crate::minion_registry::OrchestrationPhase::Completed);
                info.pr_question = Some(pr_question());
            } else {
                info.set_phase(crate::minion_registry::OrchestrationPhase::Waiting);
            }
            let refresh: RefreshFn<'_> =
                Box::new(move || Some(registry_owners(vec![("M001".to_string(), info.clone())])));
            let state = tempfile::tempdir().unwrap();
            let acquire = locker(state.path());
            let label = format!("{status:?} {on_pr} {pr_ended}");
            let mut scan = scan_with(vec![(wt, status)]);
            if pr_ended {
                let path = checkout.canonicalize().unwrap();
                scan.ended_pr_questions.insert(path);
            }
            let code = remove_worktrees_with(
                &ws,
                &scan,
                true,
                Vec::new(),
                &acquire,
                Some(refresh),
                Some(state.path()),
                &github_pr_heads,
                |_, _| Box::pin(async { Ok(false) }),
            )
            .await
            .unwrap();
            assert_eq!(code, 0, "{label}");
            assert_eq!(checkout.join("main.rs").exists(), kept, "{label}");
        }
    }

    #[tokio::test]
    async fn test_remove_worktrees_skips_prompt_running_in_checkout() {
        // A default `gru prompt` registers an ad-hoc workspace but runs in the
        // caller's directory: here, this checkout. Even with --force, and even
        // though it was alive at scan time, it blocks removal via `run_dir`.
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, _minion_dir) = setup_minion_worktree(root.path());
        let checkout = wt.path.clone();
        let ad_hoc = root.path().join("work/ad-hoc/M0pr");
        std::fs::create_dir_all(&ad_hoc).unwrap();
        let mut info = crate::minion_registry::test_support::minion_info();
        info.worktree = ad_hoc.clone();
        info.run_dir = Some(checkout.clone());
        let pid = std::process::id();
        info.pid = Some(pid);
        info.pid_start_time = crate::minion_registry::get_process_start_time(pid);
        let owners = registry_owners(vec![("M0pr".to_string(), info)]);
        assert!(owners[0].pid_alive, "precondition: prompt looks alive");

        let mut scan = scan_of(wt);
        scan.alive_ids.insert("M0pr".to_string());
        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let code = remove_worktrees(&ws, &scan, true, owners, &acquire, None, Some(state.path()))
            .await
            .unwrap();
        assert_eq!(code, 0);
        assert!(checkout.join("main.rs").exists(), "prompt's files kept");
    }

    #[test]
    fn test_run_dir_above_path_does_not_own_it() {
        // A prompt run from a parent dir (e.g. `~`) doesn't own every path below.
        let state = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let target = home.join("work/x");
        std::fs::create_dir_all(&target).unwrap();
        let acquire = locker(state.path());
        let owners = vec![RegistryOwner {
            id: "M0pr".to_string(),
            paths: vec![home.join("ad-hoc/M0pr")],
            run_dir: Some(home.clone()),
            pid_alive: true,
            waiting: false,
            pr_question: false,
        }];
        let mut claims = Claims::new(owners, HashSet::new(), &acquire);
        assert_eq!(claims.claim(&target, None).unwrap(), Vec::<String>::new());
        assert_eq!(
            claims.claim(&home, None).unwrap_err().id(),
            Some("M0pr"),
            "deleting the run dir itself is blocked"
        );
    }

    #[test]
    fn test_claims_hold_lock_until_dropped() {
        let state = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let owners = vec![RegistryOwner {
            id: "M002".to_string(),
            paths: vec![dir.path().canonicalize().unwrap()],
            run_dir: None,
            pid_alive: false,
            waiting: false,
            pr_question: false,
        }];
        let mut claims = Claims::new(owners, HashSet::new(), &acquire);
        claims.claim(dir.path(), Some("M001")).unwrap();
        assert!(claims.holds("M001") && claims.holds("M002"));
        // A worker starting now can't take the lock while cleanup holds it.
        assert!(crate::minion_lock::MinionLock::try_acquire_in_dir(state.path(), "M001").is_err());
        // Claiming an overlapping path again reuses the held locks.
        claims.claim(dir.path(), Some("M001")).unwrap();
        drop(claims);
        assert!(crate::minion_lock::MinionLock::try_acquire_in_dir(state.path(), "M001").is_ok());
    }

    #[test]
    fn test_claims_owner_alive_at_scan_is_not_blocking() {
        // An owner already alive at scan time was deliberately judged cleanable
        // (e.g. PR merged); only its lock decides.
        let state = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let owners = vec![RegistryOwner {
            id: "M001".to_string(),
            paths: vec![dir.path().canonicalize().unwrap()],
            run_dir: None,
            pid_alive: true,
            waiting: false,
            pr_question: false,
        }];
        let scan_alive: HashSet<String> = ["M001".to_string()].into_iter().collect();
        let mut claims = Claims::new(owners.clone(), scan_alive.clone(), &acquire);
        assert!(claims
            .claim_judged_path(dir.path(), dir.path(), None)
            .is_ok());
        drop(claims);
        // Orphan claims judge nobody: the same live owner blocks.
        let mut claims = Claims::new(owners.clone(), scan_alive, &acquire);
        assert_eq!(
            claims.claim(dir.path(), None).unwrap_err().id(),
            Some("M001")
        );
        drop(claims);
        let mut claims = Claims::new(owners, HashSet::new(), &acquire);
        assert_eq!(
            claims.claim(dir.path(), None).unwrap_err().id(),
            Some("M001")
        );
    }

    #[test]
    fn test_classify_orphan_path_inside_checkout_is_kept() {
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let checkout = work_dir.join("owner/repo/minion/issue-1-M001/checkout");
        let sub = checkout.join("src");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(checkout.join(".git"), "gitdir: /nowhere\n").unwrap();
        let action = classify_orphan_path(&sub, &work_dir);
        assert!(
            matches!(action, OrphanDirAction::InsideCheckout),
            "{action:?}"
        );
        // The checkout root itself is still removable.
        assert!(matches!(
            classify_orphan_path(&checkout, &work_dir),
            OrphanDirAction::Remove(_)
        ));
    }

    #[tokio::test]
    async fn test_clean_orphans_keeps_prompt_subdir_of_dirty_checkout() {
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let checkout = work_dir.join("owner/repo/minion/issue-1-M001/checkout");
        init_repo_with_commit(&checkout);
        let sub = checkout.join("src");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("lib.rs"), "// uncommitted\n").unwrap();

        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let orphans = vec![("M0pr".to_string(), sub.clone())];
        let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.registry_ids, vec!["M0pr"]);
        assert!(
            sub.join("lib.rs").exists(),
            "subdir of a checkout is never deleted"
        );
    }

    #[test]
    fn test_partition_registry_lock_overrides_dead_pid() {
        use crate::minion_registry::{test_support::minion_info, MinionMode};
        let dir = tempfile::tempdir().unwrap();
        let mk = |name: &str| {
            let mut info = minion_info();
            info.worktree = dir.path().join(name);
            let checkout = info.worktree.join("checkout");
            std::fs::create_dir_all(&checkout).unwrap();
            std::fs::write(checkout.join(".git"), "gitdir: /nowhere\n").unwrap();
            // No PID and Stopped mode: looks dead to the registry.
            info.pid = None;
            info.mode = MinionMode::Stopped;
            info
        };
        let entries = vec![
            ("M001".to_string(), mk("issue-1-M001")),
            ("M002".to_string(), mk("issue-2-M002")),
            ("M003".to_string(), {
                let mut waiting = mk("issue-3-M003");
                waiting.set_phase(crate::minion_registry::OrchestrationPhase::Waiting);
                waiting
            }),
        ];
        let part = partition_registry(entries, &|id| id == "M001");
        // Waiting for an answer: kept, though nothing is running.
        let m3 = dir.path().join("issue-3-M003/checkout");
        let m3 = m3.canonicalize().unwrap();
        assert!(part.active.contains(&m3) && !part.stopped.contains(&m3));
        assert!(!part.alive_ids.contains("M003"));

        let m1 = dir
            .path()
            .join("issue-1-M001/checkout")
            .canonicalize()
            .unwrap();
        let m2 = dir
            .path()
            .join("issue-2-M002/checkout")
            .canonicalize()
            .unwrap();
        assert!(part.active.contains(&m1) && part.locked.contains(&m1));
        assert!(!part.stopped.contains(&m1));
        assert!(part.stopped.contains(&m2) && !part.active.contains(&m2));
        assert_eq!(part.stopped_ids, vec![("M002".to_string(), m2)]);
    }

    #[test]
    fn test_is_lock_protected_without_registry_entry() {
        let wt = worktree_scanner::Worktree {
            path: PathBuf::from("/tmp/work/owner/repo/minion/issue-7-M00x/checkout"),
            branch: "minion/issue-7-M00x".to_string(),
            repo: "owner/repo".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: PathBuf::from("/tmp/repos/owner/repo.git"),
            pr_number: None,
            registry_issue: None,
        };
        let empty = HashSet::new();
        // Not in the registry at all, but its lock is held: protected.
        assert!(is_lock_protected(&wt, &wt.path, &empty, &|id| id == "M00x"));
        // Lock not held and not in the locked set: not protected by this check.
        assert!(!is_lock_protected(&wt, &wt.path, &empty, &|_| false));
        // In the locked set from the registry scan: protected.
        let locked: HashSet<_> = [wt.path.clone()].into_iter().collect();
        assert!(is_lock_protected(&wt, &wt.path, &locked, &|_| false));
    }

    #[tokio::test]
    async fn test_clean_orphans_holds_lock_through_cleanup() {
        // A resume during the dirty check or deletion must not be able to take
        // the minion's lock: clean_orphans claims it first and keeps it until
        // the caller drops the claims (after registry cleanup).
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let checkout = work_dir.join("owner/repo/minion/issue-1-M001/checkout");
        init_repo_with_commit(&checkout);

        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        for force in [false, true] {
            let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
            let orphans = vec![("M001".to_string(), checkout.clone())];
            clean_orphans(&orphans, &work_dir, force, &mut claims)
                .await
                .unwrap();
            assert!(claims.holds("M001"));
            assert!(
                crate::minion_lock::MinionLock::try_acquire_in_dir(state.path(), "M001").is_err(),
                "resume must not acquire the lock while cleanup holds it (force={force})"
            );
            drop(claims);
            assert!(
                crate::minion_lock::MinionLock::try_acquire_in_dir(state.path(), "M001").is_ok()
            );
        }
    }

    #[test]
    fn test_claims_live_overlapping_owner_blocks_even_if_alive_at_scan() {
        // A prompt on `<checkout>/src` alive at scan time was never judged for the
        // containing checkout, so it still blocks deleting it.
        let state = tempfile::tempdir().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        let checkout_path = checkout.path().canonicalize().unwrap();
        let acquire = locker(state.path());
        let owners = vec![RegistryOwner {
            id: "M0pr".to_string(),
            paths: vec![checkout_path.join("src")],
            run_dir: None,
            pid_alive: true,
            waiting: false,
            pr_question: false,
        }];
        let scan_alive: HashSet<String> = ["M0pr".to_string()].into_iter().collect();
        let mut claims = Claims::new(owners, scan_alive, &acquire);
        assert_eq!(
            claims.claim(&checkout_path, Some("M001")).unwrap_err().id(),
            Some("M0pr")
        );
        assert!(!claims.holds("M001"), "no locks kept after a refused claim");
    }

    #[test]
    fn test_orphan_container_reason() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        // A minion dir with only its own checkout/ is not a container.
        let minion_dir = root.join("issue-1-M001");
        std::fs::create_dir_all(minion_dir.join("checkout")).unwrap();
        std::fs::write(minion_dir.join("checkout/.git"), "gitdir: x\n").unwrap();
        assert!(orphan_container_reason(&minion_dir).is_none());
        // A directory that is itself a checkout is not a container.
        assert!(orphan_container_reason(&minion_dir.join("checkout")).is_none());
        // `minion/` holding other minions' checkouts is.
        let other = root.join("issue-2-M002/checkout");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join(".git"), "gitdir: x\n").unwrap();
        let reason = orphan_container_reason(&root).expect("container must be kept");
        assert!(reason.contains("2 other git checkout"), "{reason}");
    }

    #[tokio::test]
    async fn test_clean_orphans_keeps_container_of_checkouts_even_with_force() {
        // A stopped `gru prompt --worktree ~/.gru/work/owner/repo/minion`.
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let container = work_dir.join("owner/repo/minion");
        let checkout = container.join("issue-1-M001/checkout");
        init_repo_with_commit(&checkout);
        std::fs::write(checkout.join("main.rs"), "fn main() { todo!() }\n").unwrap();

        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        for force in [false, true] {
            let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
            let orphans = vec![("M0pr".to_string(), container.clone())];
            let outcome = clean_orphans(&orphans, &work_dir, force, &mut claims)
                .await
                .unwrap();
            assert_eq!(outcome.registry_ids, vec!["M0pr"], "force={force}");
            assert!(
                checkout.join("main.rs").exists(),
                "nested checkout must survive"
            );
        }
    }

    #[test]
    fn test_claims_release_frees_skipped_locks() {
        let state = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let first = claims.claim(dir.path(), Some("M001")).unwrap();
        assert_eq!(first, vec!["M001".to_string()]);
        // A second claim of an already-held ID takes nothing new.
        assert!(claims.claim(dir.path(), Some("M001")).unwrap().is_empty());
        claims.release(&first);
        assert!(!claims.holds("M001"));
        assert!(
            crate::minion_lock::MinionLock::try_acquire_in_dir(state.path(), "M001").is_ok(),
            "a skipped minion must be resumable while the clean continues"
        );
    }

    #[test]
    fn test_worktree_minion_id_requires_minion_id_shape() {
        let wt = |path: &str| worktree_scanner::Worktree {
            path: PathBuf::from(path),
            branch: String::new(),
            repo: "owner/repo".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: PathBuf::from("/tmp/repo.git"),
            pr_number: None,
            registry_issue: None,
        };
        assert_eq!(
            worktree_minion_id(&wt("/w/minion/issue-42-M0pf/checkout")).as_deref(),
            Some("M0pf")
        );
        assert_eq!(worktree_minion_id(&wt("/w/M0pf")).as_deref(), Some("M0pf"));
        assert_eq!(worktree_minion_id(&wt("/w/feature-branch/checkout")), None);
        assert_eq!(worktree_minion_id(&wt("/w/pr-12-fix-M.x/checkout")), None);
    }

    #[tokio::test]
    async fn test_remove_worktrees_checks_owners_of_whole_minion_dir() {
        // A live prompt registered on a sibling path inside the minion dir
        // (not overlapping checkout/) must still block deleting the minion dir.
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
        let notes = minion_dir.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let owners = vec![RegistryOwner {
            id: "M0pr".to_string(),
            paths: vec![notes.canonicalize().unwrap()],
            run_dir: None,
            pid_alive: true,
            waiting: false,
            pr_question: false,
        }];
        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let checkout = wt.path.clone();
        let code = remove_worktrees(
            &ws,
            &scan_of(wt),
            true,
            owners,
            &acquire,
            None,
            Some(state.path()),
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        assert!(checkout.join("main.rs").exists());
        assert!(notes.exists());
    }

    #[test]
    fn test_claim_judged_exempts_terminal_owner_storing_checkout() {
        // An entry storing the checkout itself (e.g. `gru prompt --worktree
        // <checkout>`), alive by PID at scan time and judged terminal, must not
        // block removal just because the minion dir is what gets deleted.
        let root = tempfile::tempdir().unwrap();
        let (_ws, wt, minion_dir) = setup_minion_worktree(root.path());
        let checkout = wt.path.clone();
        let canonical = checkout.canonicalize().unwrap();
        let owners = vec![RegistryOwner {
            id: "M0pr".to_string(),
            paths: vec![canonical.clone(), canonical],
            run_dir: None,
            pid_alive: true,
            waiting: false,
            pr_question: false,
        }];
        let mut scan = scan_of(wt);
        scan.alive_ids.insert("M0pr".to_string());
        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(owners.clone(), scan.alive_ids.clone(), &acquire);
        assert!(claims
            .claim_judged_path(&minion_dir, &checkout, Some("M001"))
            .is_ok());
        // Judging against the minion dir (the old behaviour) refuses it.
        let mut claims = Claims::new(owners, scan.alive_ids.clone(), &acquire);
        assert_eq!(
            claims
                .claim_judged_path(&minion_dir, &minion_dir, Some("M001"))
                .unwrap_err()
                .id(),
            Some("M0pr")
        );
    }

    #[tokio::test]
    async fn test_clean_orphans_checks_lock_of_dir_named_minion() {
        // Orphan entry M0pr points at issue-1-M001's dir; M001 is running (holds
        // its lock) but has no registry entry. Its directory must survive.
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let dir = work_dir.join("owner/repo/minion/issue-1-M001");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("events.jsonl"), "{}\n").unwrap();

        let state = tempfile::tempdir().unwrap();
        let _running =
            crate::minion_lock::MinionLock::try_acquire_in_dir(state.path(), "M001").unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let orphans = vec![("M0pr".to_string(), dir.clone())];
        let outcome = clean_orphans(&orphans, &work_dir, true, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.skipped_active, 1);
        assert!(outcome.registry_ids.is_empty());
        assert!(dir.join("events.jsonl").exists());
        assert!(!claims.holds("M0pr"), "partial claim must be released");
    }

    #[tokio::test]
    async fn test_clean_orphans_live_owner_on_same_path_blocks() {
        // Another entry on exactly the orphan's path, alive at scan time, was
        // never judged terminal (orphans aren't), so it blocks deletion.
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let dir = work_dir.join("owner/repo/minion/issue-1-M001");
        std::fs::create_dir_all(&dir).unwrap();
        let owners = vec![RegistryOwner {
            id: "M0pr".to_string(),
            paths: vec![dir.clone()],
            run_dir: None,
            pid_alive: true,
            waiting: false,
            pr_question: false,
        }];
        let scan_alive: HashSet<String> = ["M0pr".to_string()].into_iter().collect();
        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(owners, scan_alive, &acquire);
        let orphans = vec![("M001".to_string(), dir.clone())];
        let outcome = clean_orphans(&orphans, &work_dir, true, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.skipped_active, 1);
        assert!(dir.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_dangling_git_symlink_counts_as_checkout() {
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let checkout = work_dir.join("owner/repo/minion/issue-1-M001/checkout");
        let sub = checkout.join("src");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("lib.rs"), "// work\n").unwrap();
        std::os::unix::fs::symlink("/nonexistent/gitdir", checkout.join(".git")).unwrap();
        assert!(has_git_entry(&checkout));
        // A subdirectory is recognized as inside a checkout.
        assert!(matches!(
            classify_orphan_path(&sub, &work_dir),
            OrphanDirAction::InsideCheckout
        ));
        // The checkout itself fails its status check and is kept without --force.
        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let orphans = vec![("M001".to_string(), checkout.clone())];
        let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.skipped_dirty, 1);
        assert!(sub.join("lib.rs").exists());
    }

    #[tokio::test]
    async fn test_untracked_files_detected_despite_config() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("checkout");
        init_repo_with_commit(&checkout);
        run_git(&checkout, &["config", "status.showUntrackedFiles", "no"]);
        std::fs::create_dir_all(checkout.join("newdir")).unwrap();
        std::fs::write(checkout.join("newdir/main.rs"), "// new\n").unwrap();
        let st = check_worktree_files(&checkout).await.unwrap();
        assert!(st.has_modified, "untracked file must be seen");
        assert!(!st.only_ephemeral);
        assert!(st.porcelain.contains("newdir/main.rs"), "{}", st.porcelain);
    }

    #[test]
    fn test_claims_refresh_sees_owner_registered_after_snapshot() {
        // A prompt registers on the checkout after the owners snapshot; the
        // refresh before the claim must see it.
        let state = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        let acquire = locker(state.path());
        let late = RegistryOwner {
            id: "M0pr".to_string(),
            paths: vec![path.join("src")],
            run_dir: None,
            pid_alive: true,
            waiting: false,
            pr_question: false,
        };
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire)
            .with_refresh(Box::new(move || Some(vec![late.clone()])));
        assert_eq!(
            claims.claim(&path, Some("M001")).unwrap_err().id(),
            Some("M0pr")
        );
        assert!(!claims.holds("M001"));
    }

    #[test]
    fn test_claims_refresh_failure_blocks() {
        let state = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let mut claims =
            Claims::new(Vec::new(), HashSet::new(), &acquire).with_refresh(Box::new(|| None));
        assert_eq!(
            claims.claim(dir.path(), Some("M001")),
            Err(ClaimError::Registry)
        );
    }

    #[test]
    fn test_claim_error_names_enclosing_owner() {
        let state = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let repo_dir = dir.path().canonicalize().unwrap();
        let checkout = repo_dir.join("minion/issue-1-M001/checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        let owners = vec![RegistryOwner {
            id: "M0pr".to_string(),
            paths: vec![repo_dir.clone()],
            run_dir: None,
            pid_alive: true,
            waiting: false,
            pr_question: false,
        }];
        let acquire = locker(state.path());
        let mut claims = Claims::new(owners, HashSet::new(), &acquire);
        let err = claims.claim(&checkout, Some("M001")).unwrap_err();
        assert_eq!(
            err,
            ClaimError::Owner {
                id: "M0pr".to_string(),
                enclosing: Some(repo_dir),
            }
        );
        assert!(
            err.to_string().contains("owns enclosing directory"),
            "{err}"
        );
    }

    #[test]
    fn test_judged_owner_stays_exempt_through_checkout_removal() {
        // Full removal sequence for a PID-only terminal owner whose registry entry
        // stores the minion dir: claim, remove checkout/, re-claim the minion dir.
        // After checkout/ is gone, a refreshed entry's checkout_path() falls back
        // to the minion dir, so only the remembered judgement keeps it exempt.
        use crate::minion_registry::test_support::minion_info;
        let root = tempfile::tempdir().unwrap();
        let (_ws, wt, minion_dir) = setup_minion_worktree(root.path());
        let checkout = wt.path.clone();

        let mut info = minion_info();
        info.worktree = minion_dir.clone();
        let pid = std::process::id();
        info.pid = Some(pid);
        info.pid_start_time = crate::minion_registry::get_process_start_time(pid);
        assert!(registry_pid_alive(&info), "precondition: owner looks alive");

        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let scan_alive: HashSet<String> = ["M001".to_string()].into_iter().collect();
        let refreshed = info.clone();
        let refresh: RefreshFn<'_> = Box::new(move || {
            Some(registry_owners(vec![(
                "M001".to_string(),
                refreshed.clone(),
            )]))
        });
        let mut claims =
            Claims::new(Vec::new(), scan_alive.clone(), &acquire).with_refresh(refresh);

        let mut judged = JudgedCheckout::new(&checkout);
        claims
            .claim_judged(&minion_dir, Some(&mut judged), Some("M001"))
            .expect("judged terminal owner is exempt");
        std::fs::remove_dir_all(&checkout).unwrap();
        claims
            .claim_judged(&minion_dir, Some(&mut judged), Some("M001"))
            .expect("still exempt after checkout/ is removed");

        // Without the remembered judgement the same owner would block (by PID,
        // not by lock: release the first claims' locks first).
        drop(claims);
        let refreshed = info.clone();
        let refresh: RefreshFn<'_> = Box::new(move || {
            Some(registry_owners(vec![(
                "M001".to_string(),
                refreshed.clone(),
            )]))
        });
        let mut fresh = Claims::new(Vec::new(), scan_alive, &acquire).with_refresh(refresh);
        assert_eq!(
            fresh
                .claim_judged(&minion_dir, Some(&mut JudgedCheckout::new(&checkout)), None)
                .unwrap_err()
                .id(),
            Some("M001")
        );
    }

    #[tokio::test]
    async fn test_clean_orphans_keeps_checkout_without_git_metadata() {
        // checkout/.git is missing, so the registry path falls back to the minion
        // dir. checkout/ still holds source files: keep it without --force.
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let minion_dir = work_dir.join("owner/repo/minion/issue-1-M001");
        let src = minion_dir.join("checkout/src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("lib.rs"), "// work\n").unwrap();

        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let orphans = vec![("M001".to_string(), minion_dir.clone())];
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.skipped_dirty, 1);
        assert!(src.join("lib.rs").exists());

        // An empty checkout/ is not protected.
        std::fs::remove_dir_all(minion_dir.join("checkout")).unwrap();
        std::fs::create_dir_all(minion_dir.join("checkout")).unwrap();
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.removed, 1);
        assert!(!minion_dir.exists());
    }

    #[tokio::test]
    async fn test_clean_orphans_keeps_direct_checkout_without_git_metadata() {
        // The registry stores the checkout itself and its .git is gone: keep its
        // source files without --force, but allow metadata/ephemeral-only dirs.
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let dir = work_dir.join("owner/repo/minion/issue-1-M001");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "// work\n").unwrap();
        std::fs::write(dir.join("events.jsonl"), "{}\n").unwrap();

        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let orphans = vec![("M001".to_string(), dir.clone())];
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.skipped_dirty, 1);
        assert!(dir.join("src/lib.rs").exists());

        // Only Gru metadata and build output left: removable without --force.
        std::fs::remove_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("target/debug")).unwrap();
        std::fs::write(dir.join("target/debug/out"), "bin").unwrap();
        std::fs::write(dir.join("worker.log"), "log").unwrap();
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.removed, 1);
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn test_remove_worktrees_keeps_minion_dir_with_user_files() {
        // A clean checkout is removed, but the minion dir also holds a user file
        // next to checkout/: without --force the dir (and its registry entry)
        // is kept.
        let root = tempfile::tempdir().unwrap();
        let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
        std::fs::write(minion_dir.join("notes.md"), "my notes\n").unwrap();
        let checkout = wt.path.clone();

        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let code = remove_worktrees(
            &ws,
            &scan_of(wt),
            false,
            Vec::new(),
            &acquire,
            None,
            Some(state.path()),
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        // All-or-nothing: the checkout is kept along with the user file.
        assert!(checkout.join("main.rs").exists(), "checkout kept");
        assert!(minion_dir.join("notes.md").exists(), "user file kept");
    }

    #[tokio::test]
    async fn test_remove_worktrees_ignores_parent_outside_workspace() {
        // A `checkout/` worktree outside ~/.gru/work: its parent is never deleted,
        // so a sibling file or checkout there must not block removing it.
        let root = tempfile::tempdir().unwrap();
        let (ws, minion_wt, _) = setup_minion_worktree(root.path());
        let project = root.path().join("outside/project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("README.md"), "user file\n").unwrap();
        init_repo_with_commit(&project.join("other"));
        let checkout = project.join("checkout");
        run_git(
            &minion_wt.bare_repo_path,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                checkout.to_str().unwrap(),
            ],
        );
        let wt = worktree_scanner::Worktree {
            path: checkout.clone(),
            branch: "feature".to_string(),
            ..minion_wt
        };

        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let code = remove_worktrees(
            &ws,
            &scan_of(wt),
            false,
            Vec::new(),
            &acquire,
            None,
            Some(state.path()),
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        assert!(!checkout.exists(), "checkout removed");
        assert!(project.join("README.md").exists(), "parent left alone");
        assert!(
            project.join("other/.git").exists(),
            "sibling checkout left alone"
        );
    }

    #[test]
    fn test_gru_written_files_are_metadata() {
        for name in [
            "events.jsonl",
            ".gru_pr_state.json",
            "PR_DESCRIPTION.md",
            crate::commands::fix::PROMPT_FILENAME,
            crate::commands::fix::EXTRA_CONTEXT_FILENAME,
        ] {
            assert!(is_gru_metadata_file(name), "{name}");
        }
        assert!(!is_gru_metadata_file("notes.md"));
    }

    #[tokio::test]
    async fn test_clean_orphans_removes_completed_prompt_session() {
        // A stopped ad-hoc `gru prompt` session dir holds only Gru-written files.
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let dir = work_dir.join("prompts/M0pr");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(crate::commands::fix::PROMPT_FILENAME), "do it\n").unwrap();
        std::fs::write(dir.join("events.jsonl"), "{}\n").unwrap();
        std::fs::write(dir.join("gru.log"), "log\n").unwrap();

        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let orphans = vec![("M0pr".to_string(), dir.clone())];
        let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.removed, 1);
        assert!(!dir.exists());
    }

    #[test]
    fn test_extra_context_does_not_block_minion_dir_cleanup() {
        // `gru do --discuss` writes extra_context.txt into the minion dir; it must
        // not block cleanup. Check the decision via the same walk the removal uses.
        let root = tempfile::tempdir().unwrap();
        let (_ws, wt, minion_dir) = setup_minion_worktree(root.path());
        std::fs::write(
            minion_dir.join(crate::commands::fix::EXTRA_CONTEXT_FILENAME),
            "more context\n",
        )
        .unwrap();
        std::fs::write(minion_dir.join("gru.log"), "log\n").unwrap();
        assert_eq!(untracked_content_reason(&minion_dir, &wt.path), None);
        assert_eq!(orphan_container_reason(&minion_dir), None);
    }

    #[test]
    fn test_metadata_names_only_exempt_at_top_level() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let skip = root.join("checkout");
        std::fs::write(root.join(crate::commands::fix::PROMPT_FILENAME), "x").unwrap();
        assert_eq!(untracked_content_reason(&root, &skip), None);
        std::fs::create_dir_all(root.join("notes")).unwrap();
        std::fs::write(root.join("notes/prompt.txt"), "mine").unwrap();
        let reason = untracked_content_reason(&root, &skip).expect("nested file is user content");
        assert!(reason.contains("notes/prompt.txt"), "{reason}");
    }

    #[tokio::test]
    async fn test_clean_orphans_removes_clean_direct_checkout_with_checkout_subdir() {
        // A clean checkout stored directly that happens to track a `checkout/`
        // folder must not be mistaken for a minion dir with lost git metadata.
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let dir = work_dir.join("owner/repo/minion/issue-1-M001");
        init_repo_with_commit(&dir);
        std::fs::create_dir_all(dir.join("checkout")).unwrap();
        std::fs::write(dir.join("checkout/tracked.rs"), "// tracked\n").unwrap();
        run_git(&dir, &["add", "checkout/tracked.rs"]);
        run_git(
            &dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "more",
            ],
        );

        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let orphans = vec![("M001".to_string(), dir.clone())];
        let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.removed, 1, "clean checkout is removable");
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn test_clean_orphans_keeps_user_file_named_checkout() {
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let dir = work_dir.join("prompts/M0pr");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("checkout"), "a user file, not a dir\n").unwrap();

        let state = tempfile::tempdir().unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let orphans = vec![("M0pr".to_string(), dir.clone())];
        let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.skipped_dirty, 1);
        assert!(dir.join("checkout").is_file());
    }

    #[tokio::test]
    async fn test_clean_orphans_drops_container_entry_while_children_run() {
        // A stopped prompt registered on `minion/` (a container) while a child
        // minion inside it is running: the dir is kept, but the stale entry is
        // still dropped instead of being blocked by the child.
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let container = work_dir.join("owner/repo/minion");
        let child = container.join("issue-1-M001/checkout");
        init_repo_with_commit(&child);
        let owners = vec![RegistryOwner {
            id: "M001".to_string(),
            paths: vec![child.canonicalize().unwrap()],
            run_dir: None,
            pid_alive: true,
            waiting: false,
            pr_question: false,
        }];
        let state = tempfile::tempdir().unwrap();
        let _child_running =
            crate::minion_lock::MinionLock::try_acquire_in_dir(state.path(), "M001").unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(owners, HashSet::new(), &acquire);
        let orphans = vec![("M0pr".to_string(), container.clone())];
        let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.registry_ids, vec!["M0pr"]);
        assert_eq!(outcome.skipped_active, 0);
        assert!(child.join("main.rs").exists());
        assert!(!claims.holds("M001"));
    }

    #[test]
    fn test_enclosing_minion_ids() {
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let notes = work_dir.join("owner/repo/minion/issue-1-M001/notes");
        std::fs::create_dir_all(&notes).unwrap();
        assert_eq!(enclosing_minion_ids(&notes, &work_dir), vec!["M001"]);
        let other = work_dir.join("owner/repo/scratch");
        std::fs::create_dir_all(&other).unwrap();
        assert!(enclosing_minion_ids(&other, &work_dir).is_empty());
        // Owner/repo dirs starting with `M` are not minion IDs.
        let nested = work_dir.join("Mabc/Mdef/minion/issue-2-M002/x");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(enclosing_minion_ids(&nested, &work_dir), vec!["M002"]);
    }

    #[test]
    fn test_parse_minion_id_shape() {
        assert_eq!(parse_minion_id("issue-42-M0pf").as_deref(), Some("M0pf"));
        assert_eq!(parse_minion_id("M001").as_deref(), Some("M001"));
        assert_eq!(parse_minion_id("issue-42-M00A").as_deref(), Some("M00A"));
        assert_eq!(parse_minion_id("M1234").as_deref(), Some("M1234"));
        for name in [
            "Microsoft",
            "MyRepo",
            "Mo",
            "M",
            "M0aB",
            "M00-",
            "main",
            "Mabcdefg",
        ] {
            assert_eq!(parse_minion_id(name), None, "{name}");
        }
    }

    #[tokio::test]
    async fn test_clean_orphans_checks_lock_of_enclosing_minion() {
        // Stopped prompt M0pr ran in `<M001's minion dir>/notes`; M001 is running
        // (holds its lock) but has no registry entry. The notes dir only has
        // logs, but it must not be deleted while M001 runs.
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let notes = work_dir.join("owner/repo/minion/issue-1-M001/notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("session.log"), "log\n").unwrap();

        let state = tempfile::tempdir().unwrap();
        let _m001 =
            crate::minion_lock::MinionLock::try_acquire_in_dir(state.path(), "M001").unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let orphans = vec![("M0pr".to_string(), notes.clone())];
        let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.skipped_active, 1);
        assert!(notes.join("session.log").exists());
        assert!(!claims.holds("M0pr"), "partial claim released");
    }

    #[tokio::test]
    async fn test_clean_orphans_checks_lock_of_enclosing_ad_hoc_minion() {
        // Ad-hoc workspaces are `work/ad-hoc/<id>`, one component shallower than
        // repo workspaces; the enclosing minion must still be found.
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().canonicalize().unwrap();
        let notes = work_dir.join("ad-hoc/M001/notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("session.log"), "log\n").unwrap();
        assert_eq!(enclosing_minion_ids(&notes, &work_dir), vec!["M001"]);

        let state = tempfile::tempdir().unwrap();
        let _m001 =
            crate::minion_lock::MinionLock::try_acquire_in_dir(state.path(), "M001").unwrap();
        let acquire = locker(state.path());
        let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
        let orphans = vec![("M0pr".to_string(), notes.clone())];
        let outcome = clean_orphans(&orphans, &work_dir, false, &mut claims)
            .await
            .unwrap();
        assert_eq!(outcome.skipped_active, 1);
        assert!(notes.join("session.log").exists());
    }

    #[tokio::test]
    async fn test_remove_worktrees_checks_lock_of_enclosing_minion() {
        // A worktree at `issue-1-M001/notes/checkout`: its own dir name yields no
        // ID, but M001 (running, lock held, no registry entry) encloses it. Even
        // --force must not delete it.
        let root = tempfile::tempdir().unwrap();
        let (ws, minion_wt, minion_dir) = setup_minion_worktree(root.path());
        let notes = minion_dir.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("session.log"), "log\n").unwrap();
        let checkout = notes.join("checkout");
        run_git(
            &minion_wt.bare_repo_path,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "notes-branch",
                checkout.to_str().unwrap(),
            ],
        );
        let wt = worktree_scanner::Worktree {
            path: checkout.clone(),
            branch: "notes-branch".to_string(),
            ..minion_wt
        };

        let state = tempfile::tempdir().unwrap();
        let _m001 =
            crate::minion_lock::MinionLock::try_acquire_in_dir(state.path(), "M001").unwrap();
        let acquire = locker(state.path());
        let code = remove_worktrees(
            &ws,
            &scan_of(wt),
            true,
            Vec::new(),
            &acquire,
            None,
            Some(state.path()),
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        assert!(checkout.join("main.rs").exists(), "checkout kept");
        assert!(notes.join("session.log").exists(), "M001's files kept");
    }

    /// In a child process (see `fake_gh`): the stopped Minion M001 with PR #9 and
    /// its worktree. The PR's state is read from `$HOME/pr`; `gh pr list` finds
    /// none, and the issue is open.
    #[cfg(unix)]
    async fn setup_stopped_minion() -> (workspace::Workspace, worktree_scanner::Worktree) {
        use std::os::unix::fs::PermissionsExt;
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        std::env::set_var("PATH", format!("{}:/usr/bin:/bin", home.display()));
        for (name, value) in [("NAME", "t"), ("EMAIL", "t@t")] {
            std::env::set_var(format!("GIT_AUTHOR_{name}"), value);
            std::env::set_var(format!("GIT_COMMITTER_{name}"), value);
        }
        std::fs::write(
            home.join("gh"),
            "#!/bin/sh\ncase \"$*\" in\n\"pr view 9 \"*) cat \"$HOME/pr\" ;;\n\"pr list\"*) echo 0 ;;\n*) echo OPEN ;;\nesac\n",
        )
        .unwrap();
        std::fs::set_permissions(home.join("gh"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(home.join("pr"), "OPEN").unwrap();
        let (ws, wt, minion_dir) = setup_minion_worktree(&home);
        let (bare, url) = (&wt.bare_repo_path, "https://github.com/owner/repo.git");
        let local = format!("url.{}.insteadOf", home.join("src").display());
        run_git(bare, &["config", "remote.origin.url", url]);
        run_git(bare, &["config", &local, url]);
        let mut info = crate::minion_registry::test_support::minion_info();
        info.worktree = minion_dir;
        info.repo = "owner/repo".to_string();
        info.branch = wt.branch.clone();
        info.pr = Some("9".to_string());
        info.set_phase(crate::minion_registry::OrchestrationPhase::Completed);
        with_registry(move |reg| reg.register("M001".to_string(), info))
            .await
            .unwrap();
        (ws, wt)
    }

    #[cfg(unix)]
    async fn assert_all_there(wt: &worktree_scanner::Worktree) {
        assert!(wt.path.join("main.rs").exists(), "checkout");
        let branch = format!("refs/heads/{}", wt.branch);
        assert!(ref_exists(&wt.bare_repo_path, &branch), "branch");
        let ids = with_registry(|reg| Ok(reg.list())).await.unwrap();
        assert_eq!(ids.len(), 1, "registry entry");
    }

    /// Runs the removal as `gru clean` does.
    #[cfg(unix)]
    async fn remove_scanned(ws: &workspace::Workspace, scan: &ScanResult, force: bool) {
        let refresh: RefreshFn<'_> = Box::new(reload_registry_owners);
        let acquire = &acquire_minion_lock;
        let code = remove_worktrees(ws, scan, force, Vec::new(), acquire, Some(refresh), None)
            .await
            .unwrap();
        assert_eq!(code, 0);
    }

    /// Starts a rebase of the worktree's branch that stops on a conflict.
    #[cfg(unix)]
    fn start_rebase(checkout: &Path) {
        run_git(checkout, &["checkout", "-q", "-b", "side"]);
        std::fs::write(checkout.join("main.rs"), "side\n").unwrap();
        run_git(checkout, &["commit", "-qam", "side"]);
        run_git(checkout, &["checkout", "-q", "minion/issue-1-M001"]);
        std::fs::write(checkout.join("main.rs"), "mine\n").unwrap();
        run_git(checkout, &["commit", "-qam", "mine"]);
        let rebase = std::process::Command::new("git")
            .arg("-C")
            .arg(checkout)
            .args(["rebase", "side"])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(!rebase.status.success(), "rebase should stop");
    }

    /// Issue #1082.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_scan_during_rebase_keeps_worktree() {
        let test = "commands::clean::tests::test_scan_during_rebase_keeps_worktree";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (ws, wt) = setup_stopped_minion().await;
        start_rebase(&wt.path);

        let scan = scan_worktrees(&ws, "main", false).await.unwrap().unwrap();
        assert!(scan.orphaned_minions.is_empty());
        assert!(scan.cleanable.is_empty());
        assert_eq!(scan.kept.len(), 1);
        assert_eq!(scan.kept[0].0.branch, wt.branch);
        assert_eq!(scan.kept[0].1, "a rebase is in progress");

        std::fs::write(wt.path.join("main.rs"), "resolved\n").unwrap();
        run_git(&wt.path, &["add", "main.rs"]);
        run_git(
            &wt.path,
            &["-c", "core.editor=true", "rebase", "--continue"],
        );
        remove_scanned(&ws, &scan, false).await;
        assert_all_there(&wt).await;

        // Not even if the scan took it for an orphan, as it did before.
        let mut scan = scan_with(Vec::new());
        let checkout = wt.path.canonicalize().unwrap();
        scan.orphaned_minions.push(("M001".to_string(), checkout));
        for force in [false, true] {
            remove_scanned(&ws, &scan, force).await;
            assert_all_there(&wt).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_scan_keeps_detached_head() {
        let test = "commands::clean::tests::test_scan_keeps_detached_head";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (ws, wt) = setup_stopped_minion().await;
        let pr = PathBuf::from(std::env::var_os("HOME").unwrap()).join("pr");
        run_git(&wt.path, &["checkout", "-q", "--detach"]);

        // All commits are on `main`, but the PR is open.
        let scan = scan_worktrees(&ws, "main", false).await.unwrap().unwrap();
        assert!(scan.orphaned_minions.is_empty() && scan.cleanable.is_empty());
        assert_eq!(scan.skipped_open_prs.len(), 1);

        // With the PR closed, the commits decide.
        std::fs::write(&pr, "CLOSED").unwrap();
        let earlier = scan_worktrees(&ws, "main", false).await.unwrap().unwrap();
        assert_eq!(earlier.cleanable.len(), 1);
        commit_file(&wt.path, "work.rs");
        let scan = scan_worktrees(&ws, "main", false).await.unwrap().unwrap();
        assert!(scan.orphaned_minions.is_empty() && scan.cleanable.is_empty());
        let reason = "HEAD is detached, and it has commits that aren't pushed or merged";
        assert_eq!(scan.kept[0].1, reason);
        // The same if the commit was made after the scan.
        remove_scanned(&ws, &earlier, false).await;
        assert_all_there(&wt).await;

        // On the branch only.
        run_git(&wt.path, &["checkout", "-q", "-B", &wt.branch]);
        run_git(&wt.path, &["checkout", "-q", "--detach", "main"]);
        let scan = scan_worktrees(&ws, "main", false).await.unwrap().unwrap();
        assert!(scan.kept[0].1.contains("branch minion/issue-1-M001 has"));
        remove_scanned(&ws, &earlier, false).await;
        assert_all_there(&wt).await;

        // Pushed, but the PR was reopened after the scan.
        let pushed = "refs/remotes/origin/pushed";
        run_git(&wt.bare_repo_path, &["update-ref", pushed, &wt.branch]);
        std::fs::write(&pr, "OPEN").unwrap();
        remove_scanned(&ws, &earlier, false).await;
        assert_all_there(&wt).await;

        std::fs::write(&pr, "CLOSED").unwrap();
        remove_scanned(&ws, &earlier, false).await;
        assert!(!wt.path.exists());
        let left = with_registry(|reg| Ok(reg.list())).await.unwrap();
        assert!(left.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_force_removes_worktree_during_rebase() {
        let test = "commands::clean::tests::test_force_removes_worktree_during_rebase";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (ws, wt) = setup_stopped_minion().await;
        start_rebase(&wt.path);
        let pr = PathBuf::from(std::env::var_os("HOME").unwrap()).join("pr");
        std::fs::write(pr, "CLOSED").unwrap();
        let scan = scan_worktrees(&ws, "main", true).await.unwrap().unwrap();
        assert_eq!(scan.cleanable.len(), 1);
        remove_scanned(&ws, &scan, true).await;
        assert!(!wt.path.exists());
    }

    #[tokio::test]
    async fn test_check_checkout_keeps_when_unsure() {
        use worktree_scanner::WorktreeStatus::{Merged, MinionStopped};
        let root = tempfile::tempdir().unwrap();
        let (_ws, wt, _dir) = setup_minion_worktree(root.path());
        let check = |status, open_pr: PrOpenFn| {
            let wt = wt.clone();
            async move {
                check_checkout(&wt, &status, false, &[], &github_pr_heads, Some(open_pr))
                    .await
                    .map(|checked| checked.head.branch)
            }
        };
        let open: PrOpenFn = |_, _| Box::pin(async { Ok(true) });
        let unknown: PrOpenFn = |_, _| Box::pin(async { anyhow::bail!("offline") });
        // The work on the branch is over, whatever the PR.
        assert_eq!(check(Merged, open).await, Ok(Some(wt.branch.clone())));
        assert_eq!(
            check(MinionStopped, open).await,
            Err("its PR is open".to_string())
        );
        let reason = check(MinionStopped, unknown).await.unwrap_err();
        assert!(reason.contains("could not check"), "{reason}");

        run_git(&wt.path, &["bisect", "start"]);
        let reason = check(Merged, open).await.unwrap_err();
        assert_eq!(reason, "a bisect is in progress");
        run_git(&wt.path, &["bisect", "reset"]);

        run_git(&wt.path, &["checkout", "-q", "-b", "other"]);
        let reason = check(Merged, open).await.unwrap_err();
        assert!(reason.contains("branch other"), "{reason}");

        std::fs::write(wt.path.join(".git"), "gitdir: /nowhere\n").unwrap();
        let reason = check(Merged, open).await.unwrap_err();
        assert!(reason.contains("could not check"), "{reason}");
    }

    #[test]
    fn test_registered_branch_prefers_own_minion() {
        let wt = worktree_scanner::Worktree {
            path: PathBuf::from("/work/o/r/minion/issue-1-M002/checkout"),
            branch: String::new(),
            repo: "o/r".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: PathBuf::from("/repos/o/r.git"),
            pr_number: None,
            registry_issue: None,
        };
        let entry = |id: &str, branch: &str| (id.to_string(), branch.to_string());
        let mut minions = vec![entry("M001", "prompt"), entry("M002", "own")];
        assert_eq!(registered_branch(&wt, Some(&minions)), "own");
        minions[1].1.clear();
        assert_eq!(registered_branch(&wt, Some(&minions)), "prompt");
        assert_eq!(registered_branch(&wt, None), "");
    }

    /// A worktree the scan can't match to a repo isn't an orphan, and one whose
    /// directory was moved during a rebase isn't pruned.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_scan_keeps_unlisted_and_moved_worktrees() {
        let test = "commands::clean::tests::test_scan_keeps_unlisted_and_moved_worktrees";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (ws, wt) = setup_stopped_minion().await;
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        // A second repo, so that the scan finds a worktree at all.
        let other = ws.repos().join("owner/other.git");
        let (from, to) = (&wt.bare_repo_path, other.to_str().unwrap());
        run_git(from, &["clone", "-q", "--bare", ".", to]);
        let url = "https://github.com/owner/other.git";
        run_git(&other, &["config", "remote.origin.url", url]);
        let local = format!("url.{}.insteadOf", home.join("src").display());
        run_git(&other, &["config", &local, url]);
        let second = home.join("second");
        run_git(
            &other,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                second.to_str().unwrap(),
            ],
        );

        run_git(
            &wt.bare_repo_path,
            &["config", "--unset", "remote.origin.url"],
        );
        let scan = scan_worktrees(&ws, "main", false).await.unwrap().unwrap();
        assert!(scan.orphaned_minions.is_empty() && scan.cleanable.is_empty());
        assert_eq!(scan.unlisted_worktrees.len(), 1);
        assert_eq!(scan.unlisted_worktrees[0].0, "M001");

        // Two stale references, one of them with its commits on a branch.
        let third = home.join("third");
        run_git(
            &other,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "third",
                third.to_str().unwrap(),
            ],
        );
        std::fs::remove_dir_all(&third).unwrap();
        let earlier = scan_worktrees(&ws, "main", false).await.unwrap().unwrap();
        assert_eq!(earlier.stale_bare_repos.values().sum::<usize>(), 1);
        std::fs::rename(&second, home.join("moved")).unwrap();
        let scan = scan_worktrees(&ws, "main", false).await.unwrap().unwrap();
        assert!(scan.stale_bare_repos.is_empty());
        assert_eq!(scan.kept.len(), 1);
        let reason = &scan.kept[0].1;
        assert!(reason.contains("worktree remove --force"), "{reason}");
        assert!(reason.contains("worktree repair"), "{reason}");

        // Not pruned either if the directory was moved after the scan.
        let admin = other.join("worktrees");
        remove_scanned(&ws, &earlier, false).await;
        assert!(admin.join("second").exists() && admin.join("third").exists());

        let scan = scan_worktrees(&ws, "main", true).await.unwrap().unwrap();
        assert_eq!(scan.stale_bare_repos.values().sum::<usize>(), 2);
        assert!(scan.kept.is_empty());
        remove_scanned(&ws, &earlier, true).await;
        assert!(!admin.join("second").exists() && !admin.join("third").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_force_checks_open_pr_again() {
        let test = "commands::clean::tests::test_force_checks_open_pr_again";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (ws, wt) = setup_stopped_minion().await;
        let pr = PathBuf::from(std::env::var_os("HOME").unwrap()).join("pr");
        std::fs::write(&pr, "CLOSED").unwrap();
        let scan = scan_worktrees(&ws, "main", true).await.unwrap().unwrap();
        assert_eq!(scan.cleanable.len(), 1);
        // Reopened since the scan.
        std::fs::write(&pr, "OPEN").unwrap();
        remove_scanned(&ws, &scan, true).await;
        assert_all_there(&wt).await;
        // `gh` fails.
        std::fs::remove_file(&pr).unwrap();
        remove_scanned(&ws, &scan, true).await;
        assert_all_there(&wt).await;
        std::fs::write(&pr, "CLOSED").unwrap();
        remove_scanned(&ws, &scan, true).await;
        assert!(!wt.path.exists());
    }

    /// The registry still has the Minion, whose directory isn't an orphan.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_scan_keeps_minion_dir_of_moved_checkout() {
        let test = "commands::clean::tests::test_scan_keeps_minion_dir_of_moved_checkout";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (ws, wt) = setup_stopped_minion().await;
        run_git(&wt.path, &["checkout", "-q", "--detach"]);
        let minion_dir = wt.path.parent().unwrap();
        std::fs::rename(&wt.path, ws.work().join("moved")).unwrap();
        let scan = scan_worktrees(&ws, "main", false).await.unwrap().unwrap();
        assert_eq!(scan.kept.len(), 1);
        assert!(scan.orphaned_minions.is_empty());
        remove_scanned(&ws, &scan, false).await;
        assert!(minion_dir.join("events.jsonl").exists());
        let entries = with_registry(|reg| Ok(reg.list())).await.unwrap();
        assert_eq!(entries.len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_scan_looks_up_registered_pr_in_its_repo() {
        let test = "commands::clean::tests::test_scan_looks_up_registered_pr_in_its_repo";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (ws, wt) = setup_stopped_minion().await;
        let gh = PathBuf::from(std::env::var_os("HOME").unwrap()).join("gh");
        // The fork the branch is in has another PR #9.
        std::fs::write(
            gh,
            "#!/bin/sh\ncase \"$*\" in\n\"pr view 9 --repo base/repo \"*) echo OPEN ;;\n\"pr view\"*) echo CLOSED ;;\n\"pr list\"*) echo 0 ;;\n*) echo OPEN ;;\nesac\n",
        )
        .unwrap();
        with_registry(|reg| reg.update("M001", |info| info.repo = "base/repo".to_string()))
            .await
            .unwrap();
        run_git(&wt.path, &["checkout", "-q", "--detach"]);
        let scan = scan_worktrees(&ws, "main", false).await.unwrap().unwrap();
        assert_eq!(scan.skipped_open_prs.len(), 1);

        // Neither a branch nor a PR to look up, as for a `gru prompt`.
        with_registry(|reg| {
            reg.update("M001", |info| {
                info.pr = None;
                info.branch.clear();
            })
        })
        .await
        .unwrap();
        let scan = scan_worktrees(&ws, "main", false).await.unwrap().unwrap();
        assert!(scan.cleanable.is_empty());
        assert!(scan.kept[0].1.contains("no branch or PR"));
        let scan = scan_worktrees(&ws, "main", true).await.unwrap().unwrap();
        assert_eq!(scan.cleanable.len(), 1);
        remove_scanned(&ws, &scan, true).await;
        assert!(!wt.path.exists());
    }
}
