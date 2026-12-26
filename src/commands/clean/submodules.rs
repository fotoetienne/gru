//! Checks whether anything in the submodules of a worktree would be lost with it.
//!
//! Git doesn't remove a worktree with submodules unless it is forced to, and then
//! it checks nothing. The repositories of the submodules go with the worktree.
//! They are in `modules` in its git directory, also those of submodules that the
//! checked-out commit no longer has, or in the checkout itself.

use super::{bare_git, check_worktree_files, has_git_entry};
use crate::git::{abandoned_operation_hint, operation_in_git_dir};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Whether `checkout` has submodules, so that git has to be forced to remove it.
/// Fails with the reason if something in them would be lost, or may be.
///
/// Uncommitted changes, unfinished rebases and the like, and commits that no
/// remote-tracking ref has count as lost. The remote may have dropped a commit
/// that such a ref has, but the submodule has no merged PR to go by.
///
/// Commits that only a tag has don't count: a fetched tag needn't be on any remote
/// branch, and it looks the same as a local one. But if such a commit is checked
/// out, the worktree stays, as nothing here proves that it came from the remote.
pub(super) async fn check(checkout: &Path) -> Result<bool> {
    let own_git_dir = git_dir(checkout).await?;
    let is_populated = |link: &String| has_git_entry(&checkout.join(link));
    // Git refuses in the same cases.
    if !own_git_dir.join("modules").is_dir() && !gitlinks(checkout).await?.iter().any(is_populated)
    {
        return Ok(false);
    }

    // The submodules' git directories, with the names to report them by.
    let mut repos = BTreeMap::new();
    // Relative to `checkout`.
    let mut work_trees = vec![PathBuf::new()];
    while let Some(parent) = work_trees.pop() {
        let dir = checkout.join(&parent);
        let listed = listed_submodules(&dir).await?;
        for link in gitlinks(&dir).await? {
            let name = parent.join(&link);
            let shown = name.display();
            let work_tree = dir.join(&link);
            if !has_git_entry(&work_tree) {
                // Not initialized. Git doesn't look at what is in there.
                if has_entries(&work_tree)? {
                    anyhow::bail!("submodule {shown} has files, but no repository");
                }
                continue;
            }
            if !listed.contains(&link) {
                anyhow::bail!(
                    "{shown} is a repository that .gitmodules doesn't list, so this may be the \
                     only copy"
                );
            }
            let context = || format!("could not check submodule {}", name.display());
            let repo = git_dir(&work_tree).await.with_context(context)?;
            // The status of `checkout` doesn't show everything: config such as
            // `status.showUntrackedFiles` still applies to its submodules.
            let files = check_worktree_files(&work_tree)
                .await
                .with_context(context)?;
            if files.has_modified {
                let summary = files.summary();
                anyhow::bail!("submodule {shown} has uncommitted changes ({summary})");
            }
            repos.insert(repo, name.clone());
            work_trees.push(name);
        }
    }
    add_unused_repos(&own_git_dir, &mut repos)?;

    for (repo, name) in &repos {
        let name = name.display();
        let context = || format!("could not check submodule {name}");
        // `git reset --hard` during a rebase leaves no change, while what is still
        // to be picked is only in the rebase's own files.
        if let Some(op) = operation_in_git_dir(repo).with_context(context)? {
            let hint = abandoned_operation_hint(op);
            anyhow::bail!("in submodule {name}, a {op} is in progress{hint}");
        }
        if has_unpushed_commits(repo).await.with_context(context)? {
            anyhow::bail!("submodule {name} has commits that aren't on any remote branch");
        }
    }
    Ok(true)
}

async fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = bare_git(dir, args)
        .output()
        .await
        .context("failed to run git")?;
    if !out.status.success() {
        anyhow::bail!(
            "git failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// The git directory that the `.git` of `checkout` is or refers to.
async fn git_dir(checkout: &Path) -> Result<PathBuf> {
    // Without `--git-dir`, git goes on to the parent directories if `.git` is
    // broken.
    let args = ["--git-dir=.git", "rev-parse", "--absolute-git-dir"];
    let out = String::from_utf8(git(checkout, &args).await?).context("path isn't UTF-8")?;
    Ok(PathBuf::from(out.trim_end_matches('\n')))
}

/// Paths of the submodules in the index of `checkout`.
async fn gitlinks(checkout: &Path) -> Result<Vec<String>> {
    let files = git(checkout, &["ls-files", "--stage", "-z"]).await?;
    files
        .split(|byte| *byte == 0)
        .filter(|entry| entry.starts_with(b"160000 "))
        .map(|entry| {
            let entry = std::str::from_utf8(entry).context("a submodule's path isn't UTF-8")?;
            let (_, path) = entry
                .split_once('\t')
                .context("unexpected output of `git ls-files`")?;
            Ok(path.to_string())
        })
        .collect()
}

/// Paths of the submodules in the `.gitmodules` of `checkout`.
async fn listed_submodules(checkout: &Path) -> Result<HashSet<String>> {
    let pattern = r"^submodule\..*\.path$";
    let args = ["config", "-z", "--file=.gitmodules", "--get-regexp"];
    let out = bare_git(checkout, &args)
        .arg(pattern)
        .output()
        .await
        .context("failed to run `git config`")?;
    match out.status.code() {
        Some(0) => {}
        // Nothing found, or no such file.
        Some(1) => return Ok(HashSet::new()),
        _ => anyhow::bail!(
            "could not read .gitmodules: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
    let entries = String::from_utf8_lossy(&out.stdout);
    let paths = entries.split('\0').filter_map(|e| e.split_once('\n'));
    Ok(paths.map(|(_, path)| path.to_string()).collect())
}

fn has_entries(dir: &Path) -> Result<bool> {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => Ok(entries.next().is_some()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("could not read {}", dir.display())),
    }
}

/// Adds the repositories that no submodule in the checkout uses any more: those
/// left in the `modules` of `own_git_dir` or of one of `repos`.
fn add_unused_repos(own_git_dir: &Path, repos: &mut BTreeMap<PathBuf, PathBuf>) -> Result<()> {
    let mut dirs = vec![(own_git_dir.join("modules"), PathBuf::new())];
    dirs.extend(
        repos
            .iter()
            .map(|(r, name)| (r.join("modules"), name.clone())),
    );
    while let Some((dir, name)) = dirs.pop() {
        let parts = ["HEAD", "objects", "refs"];
        if parts.iter().all(|part| dir.join(part).exists()) {
            dirs.push((dir.join("modules"), name.clone()));
            repos.entry(dir).or_insert(name);
            continue;
        }
        let context = || format!("could not read {}", dir.display());
        let entries = match std::fs::read_dir(&dir) {
            // Most repositories have no `modules`.
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            entries => entries.with_context(context)?,
        };
        // The name of a submodule may have slashes.
        for entry in entries {
            let entry = entry.with_context(context)?;
            if !entry.file_type().with_context(context)?.is_dir() {
                anyhow::bail!("{} has files, but isn't a repository", dir.display());
            }
            dirs.push((entry.path(), name.join(entry.file_name())));
        }
    }
    Ok(())
}

/// Whether `repo` has commits, on a branch, a detached `HEAD`, the stash or
/// another ref except tags, that no remote-tracking ref has.
async fn has_unpushed_commits(repo: &Path) -> Result<bool> {
    // The commits at which the history of a shallow clone ends. They come from
    // the remote, but the one that is checked out often isn't on any
    // remote-tracking ref: git fetches it by its hash.
    let shallow = match std::fs::read_to_string(repo.join("shallow")) {
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        shallow => shallow.context("could not read `shallow`")?,
    };
    // Both directories given, because the configured work tree may be gone.
    let mut args = vec!["--git-dir=.", "--work-tree=.", "rev-list", "--max-count=1"];
    args.extend(["--exclude=refs/tags/*", "--all", "--not", "--remotes"]);
    args.extend(shallow.split_whitespace());
    args.push("--");
    Ok(!git(repo, &args).await?.is_empty())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{init_repo_with_commit, locker, setup_minion_worktree};
    use super::super::*;
    use super::check;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "protocol.file.allow=always"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn commit(dir: &Path, file: &str) -> String {
        std::fs::write(dir.join(file), file).unwrap();
        git(dir, &["add", file]);
        git(dir, &["commit", "-q", "-m", file]);
        git(dir, &["rev-parse", "HEAD"])
    }

    /// A Minion's worktree with the submodule `libs/x` in `vendor/x`, which has a
    /// submodule `in` itself. Both are initialized.
    struct Fixture {
        root: tempfile::TempDir,
        ws: workspace::Workspace,
        wt: worktree_scanner::Worktree,
        minion_dir: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let (ws, wt, minion_dir) = setup_minion_worktree(root.path());
            let [outer, inner] = ["outer", "inner"].map(|name| root.path().join(name));
            init_repo_with_commit(&inner);
            init_repo_with_commit(&outer);
            let url = inner.to_str().unwrap();
            git(&outer, &["submodule", "--quiet", "add", url, "in"]);
            git(&outer, &["commit", "-q", "-m", "in"]);
            let url = outer.to_str().unwrap();
            let add = ["submodule", "--quiet", "add", "--name", "libs/x", url];
            git(&wt.path, &[&add[..], &["vendor/x"]].concat());
            git(&wt.path, &["commit", "-q", "-m", "x"]);
            let init = ["submodule", "--quiet", "update", "--init", "--recursive"];
            git(&wt.path, &init);
            Self {
                root,
                ws,
                wt,
                minion_dir,
            }
        }

        fn outer(&self) -> PathBuf {
            self.wt.path.join("vendor/x")
        }

        fn inner(&self) -> PathBuf {
            self.wt.path.join("vendor/x/in")
        }

        /// Why the check wants to keep the worktree.
        async fn reason(&self) -> String {
            match check(&self.wt.path).await {
                Ok(found) => format!("removable, submodules: {found}"),
                Err(e) => format!("{e:#}"),
            }
        }

        /// Removes the worktree as `gru clean` does without `--force`, for a PR
        /// that merged with the current commit.
        async fn clean(&self) -> Removal {
            self.clean_with(false).await
        }

        async fn clean_with(&self, force: bool) -> Removal {
            let tip = git(&self.wt.path, &["rev-parse", "HEAD"]);
            let heads = move |_: &worktree_scanner::Worktree| {
                let heads = vec![tip.clone()];
                Box::pin(async move { Ok(heads) })
                    as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>
            };
            let acquire = locker(self.ws.state());
            let mut claims = Claims::new(Vec::new(), HashSet::new(), &acquire);
            let options = RemoveOptions {
                force,
                pr_question_ended: false,
                unattended: false,
                registry_dir: None,
                minion_prs: &[],
                pr_heads: &heads,
                open_pr: |_, _| Box::pin(async { Ok(false) }),
                before_removal: None,
            };
            let status = worktree_scanner::WorktreeStatus::PrMerged;
            let work_dir = canonical_work_dir(&self.ws);
            let state = self.ws.state();
            remove_worktree(&self.wt, &status, &work_dir, state, &mut claims, options)
                .await
                .unwrap()
        }
    }

    const REMOVABLE: &str = "removable, submodules: true";
    const UNPUSHED: &str = "submodule vendor/x has commits that aren't on any remote branch";

    #[tokio::test]
    async fn test_clean_removes_worktree_with_submodules() {
        let f = Fixture::new();
        git(&f.inner(), &["checkout", "-q", "-b", "fix"]);
        commit(&f.inner(), "fix.rs");
        git(&f.inner(), &["checkout", "-q", "main"]);
        // A file that doesn't matter forces the removal, but not past the check.
        let log = f.wt.path.join("debug.log");
        std::fs::write(&log, "").unwrap();
        let reason = "submodule vendor/x/in has commits that aren't on any remote branch";
        assert!(matches!(f.clean().await, Removal::Unpushed(r) if r == reason));
        assert!(f.inner().join("main.rs").exists());
        std::fs::remove_file(log).unwrap();

        git(&f.inner(), &["push", "-q", "origin", "fix"]);
        match f.clean().await {
            Removal::Removed {
                mode, branch_kept, ..
            } => assert_eq!((mode, branch_kept), ("", false)),
            Removal::Failed(e) | Removal::Kept(e) | Removal::Unpushed(e) => panic!("{e}"),
            _ => panic!("not removed"),
        }
        assert!(!f.minion_dir.exists());
    }

    #[tokio::test]
    async fn test_unpushed_commits_keep_worktree() {
        let f = Fixture::new();
        let outer = f.outer();
        // Next to an empty directory for a commit that `.gitmodules` doesn't list,
        // at which `git submodule foreach` fails.
        let head = git(&f.wt.path, &["rev-parse", "HEAD"]);
        let stray = format!("160000,{head},stray");
        git(
            &f.wt.path,
            &["update-index", "--add", "--cacheinfo", &stray],
        );
        git(&f.wt.path, &["commit", "-q", "-m", "stray"]);
        std::fs::create_dir(f.wt.path.join("stray")).unwrap();
        assert_eq!(f.reason().await, REMOVABLE);

        git(&outer, &["checkout", "-q", "--detach"]);
        let detached = commit(&outer, "detached.rs");
        assert_eq!(f.reason().await, UNPUSHED);
        git(&outer, &["push", "-q", "origin", "HEAD:refs/heads/other"]);
        assert_eq!(f.reason().await, REMOVABLE);

        std::fs::write(outer.join("main.rs"), "stashed").unwrap();
        git(&outer, &["stash", "-q"]);
        assert_eq!(f.reason().await, UNPUSHED);
        git(&outer, &["stash", "drop", "-q"]);

        // As if it was fetched with a tag, whose branch the remote doesn't have.
        git(&outer, &["tag", "v1", &detached]);
        git(&outer, &["update-ref", "-d", "refs/remotes/origin/other"]);
        assert_eq!(f.reason().await, UNPUSHED, "looks like a local commit");
        git(&outer, &["checkout", "-q", "main"]);
        assert_eq!(f.reason().await, REMOVABLE);

        commit(&outer, "unpushed.rs");
        assert_eq!(f.reason().await, UNPUSHED);
        git(&f.wt.path, &["add", "vendor/x"]);
        git(&f.wt.path, &["commit", "-q", "-m", "newer x"]);
        assert!(matches!(f.clean().await, Removal::Unpushed(r) if r == UNPUSHED));
        let removal = f.clean_with(true).await;
        assert!(matches!(removal, Removal::Removed { mode, .. } if mode == " (forced)"));
        assert!(!f.minion_dir.exists());
    }

    #[tokio::test]
    async fn test_rebase_in_submodule_keeps_worktree() {
        let f = Fixture::new();
        let outer = f.outer();
        commit(&f.root.path().join("outer"), "same.rs");
        git(&outer, &["fetch", "-q"]);
        git(&outer, &["checkout", "-q", "--detach"]);
        std::fs::write(outer.join("same.rs"), "mine").unwrap();
        git(&outer, &["add", "same.rs"]);
        git(&outer, &["commit", "-q", "-m", "mine"]);
        // Stops on a conflict. After the reset, only the rebase has the commit.
        let mut rebase = bare_git(&outer, &["-c", "user.name=t", "-c", "user.email=t@t"]);
        let rebase = rebase.args(["rebase", "origin/main"]).output().await;
        assert!(!rebase.unwrap().status.success(), "rebase should stop");
        git(&outer, &["reset", "-q", "--hard"]);
        git(&f.wt.path, &["add", "vendor/x"]);
        git(&f.wt.path, &["commit", "-q", "-m", "newer x"]);
        let status = check_worktree_files(&f.wt.path).await.unwrap();
        assert!(!status.has_modified);
        let reason = "in submodule vendor/x, a rebase is in progress";
        assert_eq!(f.reason().await, reason);
        assert!(matches!(f.clean().await, Removal::Unpushed(r) if r == reason));

        git(&outer, &["rebase", "--abort"]);
        assert_eq!(f.reason().await, UNPUSHED);
    }

    #[tokio::test]
    async fn test_uncommitted_changes_keep_worktree() {
        let f = Fixture::new();
        // Hides it from the status of the worktree.
        git(&f.outer(), &["config", "status.showUntrackedFiles", "no"]);
        std::fs::write(f.outer().join("new.rs"), "").unwrap();
        let status = check_worktree_files(&f.wt.path).await.unwrap();
        assert!(!status.has_modified);
        let reason = "submodule vendor/x has uncommitted changes (1 untracked)";
        assert_eq!(f.reason().await, reason);
        assert!(matches!(f.clean().await, Removal::Unpushed(r) if r == reason));
        std::fs::remove_file(f.outer().join("new.rs")).unwrap();

        std::fs::write(f.outer().join("main.rs"), "changed").unwrap();
        assert!(matches!(f.clean().await, Removal::Dirty(_)));
        git(&f.outer(), &["checkout", "-q", "main.rs"]);

        // Without its repository, git shows no change either.
        let inner = f.inner();
        git(&f.outer(), &["submodule", "--quiet", "deinit", "in"]);
        assert_eq!(f.reason().await, REMOVABLE);
        std::fs::write(inner.join("new.rs"), "").unwrap();
        let status = check_worktree_files(&f.wt.path).await.unwrap();
        assert!(!status.has_modified);
        let reason = "submodule vendor/x/in has files, but no repository";
        assert_eq!(f.reason().await, reason);
        assert!(matches!(f.clean().await, Removal::Unpushed(_)));
        assert!(inner.join("new.rs").exists());
    }

    #[tokio::test]
    async fn test_repositories_of_dropped_submodules_are_checked() {
        let f = Fixture::new();
        for dir in [f.outer(), f.inner()] {
            git(&dir, &["checkout", "-q", "-b", "fix"]);
            commit(&dir, "fix.rs");
            git(&dir, &["checkout", "-q", "main"]);
        }
        git(&f.wt.path, &["rm", "-q", "vendor/x"]);
        git(&f.wt.path, &["commit", "-q", "-m", "without x"]);
        assert!(!f.outer().exists());

        let git_dir = git(&f.wt.path, &["rev-parse", "--absolute-git-dir"]);
        let repo = Path::new(&git_dir).join("modules/libs/x");
        // The work tree of these is gone, which git trips over.
        let push = |repo: &Path| {
            let to = [
                "--git-dir=.",
                "--work-tree=.",
                "push",
                "-q",
                "origin",
                "fix",
            ];
            git(repo, &to);
        };
        let reason = "submodule libs/x has commits that aren't on any remote branch";
        assert_eq!(f.reason().await, reason);
        assert!(matches!(f.clean().await, Removal::Unpushed(r) if r == reason));
        push(&repo);
        let reason = "submodule libs/x/in has commits that aren't on any remote branch";
        assert_eq!(f.reason().await, reason);
        push(&repo.join("modules/in"));
        assert_eq!(f.reason().await, REMOVABLE);

        // An unfinished rebase in a repository without a work tree.
        std::fs::create_dir(repo.join("rebase-merge")).unwrap();
        let reason = "in submodule libs/x, a rebase is in progress";
        assert_eq!(f.reason().await, reason);
        std::fs::remove_dir(repo.join("rebase-merge")).unwrap();

        // Can't be checked.
        let head = std::fs::read(repo.join("HEAD")).unwrap();
        std::fs::remove_file(repo.join("HEAD")).unwrap();
        let reason = f.reason().await;
        assert!(reason.contains("modules/libs/x has files, but isn't a repository"));
        std::fs::write(repo.join("HEAD"), format!("{}\n", "1".repeat(40))).unwrap();
        let reason = f.reason().await;
        assert!(reason.starts_with("could not check submodule libs/x: git failed"));
        assert!(matches!(f.clean().await, Removal::Unpushed(_)));
        std::fs::write(repo.join("HEAD"), head).unwrap();

        assert!(matches!(f.clean().await, Removal::Removed { .. }));
        assert!(!f.minion_dir.exists() && !repo.exists());
    }

    #[tokio::test]
    async fn test_repositories_in_the_checkout_are_checked() {
        let root = tempfile::tempdir().unwrap();
        let (_, wt, _) = setup_minion_worktree(root.path());
        let checkout = wt.path;
        let reason = || async {
            match check(&checkout).await {
                Ok(found) => format!("removable, submodules: {found}"),
                Err(e) => format!("{e:#}"),
            }
        };
        assert_eq!(reason().await, "removable, submodules: false");

        // A nested repository that was committed by accident.
        let app = checkout.join("app");
        init_repo_with_commit(&app);
        git(&checkout, &["add", "app"]);
        git(&checkout, &["commit", "-q", "-m", "app"]);
        let unlisted =
            "app is a repository that .gitmodules doesn't list, so this may be the only copy";
        assert_eq!(reason().await, unlisted);

        // A real submodule now, but its `.git` is still a directory.
        let remote = root.path().join("app.git");
        let url = remote.to_str().unwrap();
        git(root.path(), &["init", "-q", "--bare", url]);
        let entry = format!("[submodule \"app\"]\n\tpath = app\n\turl = {url}\n");
        std::fs::write(checkout.join(".gitmodules"), entry).unwrap();
        assert_eq!(
            reason().await,
            "submodule app has commits that aren't on any remote branch"
        );
        git(&app, &["remote", "add", "origin", url]);
        git(&app, &["push", "-q", "origin", "main"]);
        assert!(app.join(".git").is_dir());
        assert_eq!(reason().await, REMOVABLE);

        // Git would take the worktree's repository for that of `app`.
        std::fs::remove_dir_all(app.join(".git/objects")).unwrap();
        let broken = reason().await;
        assert!(
            broken.starts_with("could not check submodule app: git failed"),
            "{broken}"
        );
    }

    #[tokio::test]
    async fn test_commits_of_shallow_submodules_count_as_pushed() {
        let f = Fixture::new();
        let outer = f.outer();
        // The worktree's commit isn't the newest one, so a shallow clone gets it
        // without any ref.
        commit(&f.root.path().join("outer"), "newer.rs");
        git(&f.wt.path, &["submodule", "--quiet", "deinit", "vendor/x"]);
        let git_dir = git(&f.wt.path, &["rev-parse", "--absolute-git-dir"]);
        std::fs::remove_dir_all(Path::new(&git_dir).join("modules")).unwrap();
        let url = format!("file://{}", f.root.path().join("outer").display());
        git(&f.wt.path, &["config", "submodule.libs/x.url", &url]);
        let init = ["submodule", "--quiet", "update", "--init", "--depth=1"];
        git(&f.wt.path, &init);
        let containing = ["for-each-ref", "--contains", "HEAD"];
        assert_eq!(git(&outer, &containing), "", "on no ref");
        assert_eq!(f.reason().await, REMOVABLE);

        commit(&outer, "fix.rs");
        assert_eq!(f.reason().await, UNPUSHED);
    }
}
