//! Whether a worktree's submodules hold work that would be lost with it.
//!
//! git removes a worktree with submodules only with `--force`, and then checks
//! nothing itself. The submodules' repositories are deleted too: they are in
//! `modules` in the worktree's git directory, or in the checkout.

use super::{bare_git, check_worktree_files, has_git_entry};
use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Why a submodule can't be checked. git doesn't show these files.
const FILES_WITHOUT_GIT: &str = "it has files but no .git";

/// Checks the submodules of the worktree at `checkout`, also nested ones and
/// those that the checked-out commit doesn't have any more. Returns whether it
/// has any, so that git has to be forced. The error says why the worktree has to
/// stay.
pub(super) async fn check(checkout: &Path) -> Result<bool> {
    let git_dir = git_dir(checkout)
        .await
        .context("could not look for submodules")?;
    // git goes by this directory, even if it is empty.
    let has_modules = git_dir.join("modules").is_dir();
    let mut todo = submodules_of(&git_dir, Some(checkout), Path::new("")).await?;
    let mut checked = HashSet::new();
    while let Some(sub) = todo.pop() {
        if !checked.insert(sub.git_dir.clone()) {
            continue;
        }
        let name = sub.name.display();
        match sub.unsaved_work().await {
            Ok(None) => {}
            Ok(Some(work)) => bail!("submodule {name} has {work}"),
            Err(e) => return Err(e).context(format!("could not check submodule {name}")),
        }
        todo.extend(submodules_of(&sub.git_dir, sub.checkout.as_deref(), &sub.name).await?);
    }
    Ok(has_modules || !checked.is_empty())
}

/// A submodule, or what is left of one.
struct Submodule {
    /// Its path if the commit around it has it, or else its name.
    name: PathBuf,
    git_dir: PathBuf,
    checkout: Option<PathBuf>,
}

impl Submodule {
    /// Work that would be lost with the submodule, if there is any.
    async fn unsaved_work(&self) -> Result<Option<String>> {
        // It may have set aside changes and commits that nothing else refers to.
        for (file, op) in crate::git::OPERATION_FILES {
            if self.git_dir.join(file).try_exists()? {
                return Ok(Some(format!("a {op} in progress")));
            }
        }
        // Their files may be anywhere, and are of no use without the repository.
        if !read_dir(&self.git_dir.join("worktrees"))?.is_empty() {
            return Ok(Some("worktrees of its own".to_string()));
        }
        // The status of the checkout around it leaves out what the submodule's own
        // configuration ignores (`status.showUntrackedFiles`, and `ignore` of
        // nested submodules).
        if let Some(checkout) = &self.checkout {
            let status = check_worktree_files(checkout).await?;
            if status.has_modified {
                let summary = status.summary();
                return Ok(Some(format!("uncommitted changes ({summary})")));
            }
            if let Some(file) = unwatched_file(checkout).await? {
                let file = file.display();
                return Ok(Some(format!(
                    "a file that git was told not to check for changes ({file})"
                )));
            }
        }
        let unpushed = has_unpushed_commits(&self.git_dir).await?;
        Ok(unpushed.then(|| "commits that aren't on any remote-tracking branch".to_string()))
    }
}

/// The submodules directly below a repository, those that its checkout has last.
/// Fails if there is something else that has to stay.
async fn submodules_of(
    git_dir: &Path,
    checkout: Option<&Path>,
    parent: &Path,
) -> Result<Vec<Submodule>> {
    let mut found = Vec::new();
    let modules = git_dir.join("modules");
    let stored = repositories(&modules)
        .with_context(|| format!("could not look for submodules in {}", modules.display()))?;
    for (git_dir, name) in stored {
        let name = parent.join(name);
        let left = work_tree(&git_dir)
            .await
            .with_context(|| format!("could not check submodule {}", name.display()))?;
        let checkout = match left {
            Some((owner, path)) if owner != git_dir => {
                // Another repository has taken its place, maybe that of a submodule.
                found.push(Submodule {
                    name: name.clone(),
                    git_dir: owner,
                    checkout: Some(path),
                });
                None
            }
            left => left.map(|(_, path)| path),
        };
        found.push(Submodule {
            name,
            git_dir,
            checkout,
        });
    }

    let Some(checkout) = checkout else {
        return Ok(found);
    };
    let mut initialized = Vec::new();
    for path in gitlinks(checkout)
        .await
        .context("could not look for submodules")?
    {
        let (dir, name) = (checkout.join(&path), parent.join(&path));
        if has_git_entry(&dir) {
            initialized.push((path, dir, name));
        } else if is_populated(&dir)? {
            bail!(
                "could not check submodule {}: {FILES_WITHOUT_GIT}",
                name.display()
            );
        }
    }
    if initialized.is_empty() {
        return Ok(found);
    }
    let listed = listed_submodules(checkout)
        .await
        .context("can't read .gitmodules")?;
    for (path, dir, name) in initialized {
        if !listed.contains(&path) {
            bail!(
                "{} is a repository of its own that .gitmodules doesn't list, so its files may \
                 exist nowhere else",
                name.display()
            );
        }
        let git_dir = self::git_dir(&dir)
            .await
            .with_context(|| format!("could not check submodule {}", name.display()))?;
        found.push(Submodule {
            name,
            git_dir,
            checkout: Some(dir),
        });
    }
    Ok(found)
}

/// The paths of the repositories that are recorded in the index of `checkout`.
async fn gitlinks(checkout: &Path) -> Result<Vec<PathBuf>> {
    let index = output(git(checkout, &["ls-files", "--stage", "-z"])).await?;
    // "<mode> <object> <stage>\t<path>"
    Ok(index
        .split(|b| *b == 0)
        .filter(|entry| entry.starts_with(b"160000 "))
        .filter_map(|entry| entry.splitn(2, |b| *b == b'\t').nth(1))
        .map(to_path)
        .collect())
}

/// The paths of the submodules that `.gitmodules` lists.
async fn listed_submodules(checkout: &Path) -> Result<HashSet<PathBuf>> {
    let mut command = git(checkout, &["config", "--file", ".gitmodules", "--null"]);
    command.args(["--get-regexp", r"^submodule\..*\.path$"]);
    // "<key>\n<path>"
    Ok(config(command)
        .await?
        .split(|b| *b == 0)
        .filter_map(|entry| entry.splitn(2, |b| *b == b'\n').nth(1))
        .map(to_path)
        .collect())
}

/// A file whose changes `git status` doesn't show, because its index entry is
/// marked `--assume-unchanged` or `--skip-worktree`. A sparse checkout marks files
/// too, but those aren't there.
async fn unwatched_file(checkout: &Path) -> Result<Option<PathBuf>> {
    let index = output(git(checkout, &["ls-files", "-v", "-z"])).await?;
    // "<tag> <path>", with the tag in lowercase for `--assume-unchanged`
    let marked = index
        .split(|b| *b == 0)
        .filter(|entry| matches!(entry.first(), Some(b'S' | b'a'..=b'z')))
        .filter_map(|entry| entry.get(2..))
        .map(to_path);
    let is_there = |path: &PathBuf| {
        let meta = checkout.join(path).symlink_metadata();
        // Submodules are checked themselves.
        meta.is_ok_and(|meta| !meta.is_dir())
    };
    Ok(marked.into_iter().find(is_there))
}

/// The checkout of a submodule's repository, if it is still there, with the git
/// directory that it belongs to now. It may be there although the commit around it
/// doesn't have the submodule any more.
async fn work_tree(repo: &Path) -> Result<Option<(PathBuf, PathBuf)>> {
    let value = config(repo_git(repo, &["config", "--null", "core.worktree"])).await?;
    let Some(path) = value.strip_suffix(b"\0") else {
        return Ok(None);
    };
    let path = repo.join(to_path(path));
    if has_git_entry(&path) {
        // Fails if git would use the repository around it.
        return Ok(Some((git_dir(&path).await?, path)));
    }
    // Files that the repository around it has now are like any others in it.
    if is_populated(&path)? && output(bare_git(&path, &["ls-files"])).await?.is_empty() {
        bail!(FILES_WITHOUT_GIT);
    }
    Ok(None)
}

/// Whether there is a directory at `path` that isn't empty.
fn is_populated(path: &Path) -> std::io::Result<bool> {
    let is_dir = path.symlink_metadata().is_ok_and(|meta| meta.is_dir());
    Ok(is_dir && !read_dir(path)?.is_empty())
}

/// The repositories in the `modules` directory of a git directory, with the names
/// of their submodules.
///
/// A name may have slashes, and parts such as "objects" or "HEAD". The directories
/// that this makes hold nothing but others, so one with a file is a repository,
/// even if it is broken.
fn repositories(modules: &Path) -> std::io::Result<Vec<(PathBuf, PathBuf)>> {
    let mut found = Vec::new();
    let mut dirs = vec![(modules.to_path_buf(), PathBuf::new())];
    while let Some((dir, name)) = dirs.pop() {
        let mut inner = Vec::new();
        let mut has_file = false;
        for entry in read_dir(&dir)? {
            if entry.file_type()?.is_dir() {
                inner.push((entry.path(), name.join(entry.file_name())));
            } else {
                has_file = true;
            }
        }
        if has_file && dir != modules {
            found.push((dir, name));
        } else {
            dirs.extend(inner);
        }
    }
    Ok(found)
}

/// The entries of a directory, none if it doesn't exist.
fn read_dir(dir: &Path) -> std::io::Result<Vec<std::fs::DirEntry>> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries.collect(),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Whether the repository has commits that aren't known to be on a remote: on a
/// branch, a detached `HEAD` or in the stash. There is no PR to go by, so the
/// remote-tracking branches decide, also for the Lab. In a clone of a single
/// branch, such as a shallow one, git doesn't create them for others it pushes.
///
/// Tags don't count either way. Fetched ones needn't be on any branch, and can't
/// be told from local ones.
async fn has_unpushed_commits(repo: &Path) -> Result<bool> {
    let mut command = repo_git(repo, &["rev-list", "--exclude=refs/tags/*", "--all"]);
    command.args(["--not", "--remotes"]);
    let commits = output(command).await?;
    // In a shallow clone, the checked-out commit may be on no branch git knows.
    // Those whose parents are missing were fetched, though. With a depth above 1,
    // that isn't the checked-out one, which then can't be told from a local one.
    let fetched = match std::fs::read(repo.join("shallow")) {
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        content => content.context("can't read its list of shallow commits")?,
    };
    let fetched: HashSet<&[u8]> = fetched.split(|b| *b == b'\n').collect();
    let mut commits = commits.split(|b| *b == b'\n').filter(|id| !id.is_empty());
    Ok(commits.any(|id| !fetched.contains(id)))
}

async fn git_dir(checkout: &Path) -> Result<PathBuf> {
    let out = output(git(checkout, &["rev-parse", "--absolute-git-dir"])).await?;
    Ok(to_path(out.strip_suffix(b"\n").unwrap_or(&out)))
}

fn to_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(bytes))
}

/// A git command in a checkout. If that has a broken `.git`, git fails, instead
/// of using a repository further up.
fn git(checkout: &Path, args: &[&str]) -> Command {
    let mut command = bare_git(checkout, args);
    if let Some(parent) = checkout.parent() {
        command.env("GIT_CEILING_DIRECTORIES", parent);
    }
    command
}

/// A git command in a submodule's git directory. Without the options, git fails
/// if the submodule's work tree is gone.
fn repo_git(repo: &Path, args: &[&str]) -> Command {
    bare_git(repo, &[&["--git-dir=.", "--work-tree=."], args].concat())
}

async fn output(mut command: Command) -> Result<Vec<u8>> {
    let output = command.output().await.context("failed to run git")?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(output.stdout)
}

/// The output of `git config`, empty if nothing is set.
async fn config(mut command: Command) -> Result<Vec<u8>> {
    let output = command.output().await.context("failed to run git")?;
    if !matches!(output.status.code(), Some(0 | 1)) {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "protocol.file.allow=always"])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn commit(dir: &Path, name: &str) {
        fs::write(dir.join(name), name).unwrap();
        git(dir, &["add", name]);
        git(dir, &["commit", "-q", "-m", name]);
    }

    fn new_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "-b", "main"]);
        commit(dir, "base");
    }

    fn url(dir: &Path) -> String {
        format!("file://{}", dir.display())
    }

    fn add_submodule(dir: &Path, source: &Path, path: &str) {
        git(dir, &["submodule", "--quiet", "add", &url(source), path]);
        git(dir, &["commit", "-q", "-m", path]);
    }

    /// `lib` with the submodule `deep`, and a linked worktree `wt` with the
    /// initialized submodule `libs/lib`.
    struct Fixture {
        root: tempfile::TempDir,
        wt: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let path = |name: &str| root.path().join(name);
            for name in ["deep", "lib", "main"] {
                new_repo(&path(name));
            }
            add_submodule(&path("lib"), &path("deep"), "deep");
            let wt = path("wt");
            let add = ["worktree", "add", "-q", "-b", "work", wt.to_str().unwrap()];
            git(&path("main"), &add);
            add_submodule(&wt, &path("lib"), "libs/lib");
            let update = ["submodule", "--quiet", "update", "--init", "--recursive"];
            git(&wt, &update);
            Self { root, wt }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.root.path().join(name)
        }

        /// The repository of `libs/lib`.
        fn lib_repo(&self) -> PathBuf {
            self.path("main/.git/worktrees/wt/modules/libs/lib")
        }

        /// Whether the worktree has submodules, none of which keep it.
        async fn may_go(&self) -> bool {
            check(&self.wt).await.unwrap()
        }

        async fn kept(&self) -> String {
            format!("{:#}", check(&self.wt).await.unwrap_err())
        }
    }

    /// Makes a commit on a new branch, and checks out what was there before.
    fn commit_aside(dir: &Path, branch: &str) {
        let head = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["checkout", "-q", "-b", branch]);
        commit(dir, branch);
        git(dir, &["checkout", "-q", "--detach", &head]);
    }

    #[tokio::test]
    async fn test_commits_have_to_be_pushed() {
        let f = Fixture::new();
        assert!(f.may_go().await);
        assert!(!check(&f.path("main")).await.unwrap(), "has none");

        for (sub, name) in [("libs/lib", "libs/lib"), ("libs/lib/deep", "libs/lib/deep")] {
            let sub = f.wt.join(sub);
            commit_aside(&sub, "side");
            let reason =
                format!("submodule {name} has commits that aren't on any remote-tracking branch");
            assert_eq!(f.kept().await, reason);
            git(&sub, &["push", "-q", "origin", "side"]);
            assert!(f.may_go().await);
        }

        let lib = f.wt.join("libs/lib");
        fs::write(lib.join("base"), "stashed").unwrap();
        git(&lib, &["stash", "-q"]);
        assert!(f.kept().await.contains("libs/lib has commits"));
        git(&lib, &["stash", "drop", "-q"]);

        // The worktree's commit has the new one, but nobody could check it out.
        git(&lib, &["checkout", "-q", "--detach"]);
        commit(&lib, "detached");
        git(&f.wt, &["commit", "-qam", "update lib"]);
        assert!(f.kept().await.contains("libs/lib has commits"));
        git(&lib, &["push", "-q", "origin", "HEAD:refs/heads/detached"]);
        assert!(f.may_go().await);

        fs::remove_file(f.lib_repo().join("HEAD")).unwrap();
        assert!(f
            .kept()
            .await
            .contains("could not check submodule libs/lib"));
    }

    #[tokio::test]
    async fn test_dropped_submodules_are_checked() {
        let f = Fixture::new();
        for (sub, branch) in [("libs/lib", "side"), ("libs/lib/deep", "deeper")] {
            commit_aside(&f.wt.join(sub), branch);
        }
        git(&f.wt, &["rm", "-q", "libs/lib"]);
        git(&f.wt, &["commit", "-q", "-m", "drop"]);
        assert!(!f.wt.join("libs/lib").exists());
        let push = |repo: &Path, branch: &str| {
            let options = ["--git-dir=.", "--work-tree=.", "push", "-q", "origin"];
            git(repo, &[&options[..], &[branch]].concat());
        };
        assert!(f.kept().await.contains("submodule libs/lib has commits"));
        push(&f.lib_repo(), "side");
        let reason = f.kept().await;
        assert!(reason.contains("submodule libs/lib/deep has"), "{reason}");
        push(&f.lib_repo().join("modules/deep"), "deeper");
        assert!(f.may_go().await);

        // Broken, so that it can't be checked.
        fs::remove_dir_all(f.lib_repo().join("refs")).unwrap();
        assert!(f
            .kept()
            .await
            .contains("could not check submodule libs/lib"));
    }

    /// `git status` in the worktree shows none of these changes.
    #[tokio::test]
    async fn test_hidden_changes_are_found() {
        let f = Fixture::new();
        let lib = f.wt.join("libs/lib");
        let is_clean = || async { !check_worktree_files(&f.wt).await.unwrap().has_modified };

        git(&lib, &["config", "status.showUntrackedFiles", "no"]);
        fs::write(lib.join("new"), "").unwrap();
        assert!(is_clean().await);
        let reason = "submodule libs/lib has uncommitted changes (1 untracked)";
        assert_eq!(f.kept().await, reason);
        fs::remove_file(lib.join("new")).unwrap();

        git(&lib, &["config", "submodule.deep.ignore", "all"]);
        fs::write(lib.join("deep/base"), "changed").unwrap();
        assert!(is_clean().await);
        assert!(f.kept().await.contains("libs/lib has uncommitted changes"));
        git(&lib.join("deep"), &["checkout", "-q", "base"]);
        assert!(f.may_go().await);

        // No repository, or a broken one: git would use the one around it.
        let link = fs::read(lib.join(".git")).unwrap();
        fs::remove_file(lib.join(".git")).unwrap();
        assert!(is_clean().await);
        let reason = "could not check submodule libs/lib: it has files but no .git";
        assert_eq!(f.kept().await, reason);
        fs::create_dir(lib.join(".git")).unwrap();
        assert!(f
            .kept()
            .await
            .contains("could not check submodule libs/lib"));
        fs::remove_dir(lib.join(".git")).unwrap();
        fs::write(lib.join(".git"), link).unwrap();
        assert!(f.may_go().await);
    }

    #[tokio::test]
    async fn test_repositories_in_the_checkout() {
        let f = Fixture::new();
        // A submodule with its repository in the checkout.
        let (own, lib) = (f.wt.join("own"), url(&f.path("lib")));
        git(&f.wt, &["clone", "-q", &lib, "own"]);
        git(&f.wt, &["submodule", "--quiet", "add", &lib, "./own"]);
        git(&f.wt, &["commit", "-q", "-m", "own"]);
        assert!(own.join(".git").is_dir());
        assert!(f.may_go().await);
        commit_aside(&own, "side");
        assert!(f.kept().await.contains("submodule own has commits"));
        git(&own, &["push", "-q", "origin", "side"]);
        assert!(f.may_go().await);

        // One that isn't a submodule, even if all its commits are pushed.
        git(&f.wt, &["clone", "-q", &lib, "scaffold"]);
        git(&f.wt, &["add", "scaffold"]);
        git(&f.wt, &["commit", "-q", "-m", "scaffold"]);
        let reason = f.kept().await;
        assert!(
            reason.starts_with("scaffold is a repository of its own"),
            "{reason}"
        );
        // Other worktrees have only an empty directory in its place.
        fs::remove_dir_all(f.wt.join("scaffold")).unwrap();
        fs::create_dir(f.wt.join("scaffold")).unwrap();
        assert!(f.may_go().await);
        // Not even files that Gru deletes elsewhere may go: git doesn't show them.
        for file in ["new.rs", "prompt.txt", "run.log"] {
            fs::write(f.wt.join("scaffold").join(file), "").unwrap();
            let reason = "could not check submodule scaffold: it has files but no .git";
            assert_eq!(f.kept().await, reason);
            fs::remove_file(f.wt.join("scaffold").join(file)).unwrap();
        }
    }

    /// The commit that a shallow clone has checked out may be on no branch.
    #[tokio::test]
    async fn test_shallow_submodules() {
        let f = Fixture::new();
        let deep = f.path("deep");
        commit(&deep, "pinned");
        let sub = f.wt.join("shallow");
        add_submodule(&f.wt, &deep, "shallow");
        commit(&deep, "newer");
        git(&f.wt, &["submodule", "--quiet", "deinit", "shallow"]);
        let repo = f.path("main/.git/worktrees/wt/modules/shallow");
        fs::remove_dir_all(&repo).unwrap();
        let update = ["submodule", "--quiet", "update", "--init", "--depth", "1"];
        git(&f.wt, &[&update[..], &["shallow"]].concat());
        assert!(git(&sub, &["branch", "-r", "--contains", "HEAD"]).is_empty());

        assert!(f.may_go().await);
        commit_aside(&sub, "side");
        assert!(f.kept().await.contains("submodule shallow has commits"));
    }

    /// The status shows nothing during these, and no ref has what they set aside.
    #[tokio::test]
    async fn test_operations_in_progress() {
        let f = Fixture::new();
        let lib = f.wt.join("libs/lib");
        fs::write(lib.join("base"), "only in the autostash").unwrap();
        let editor = ["-c", "sequence.editor=true"];
        let rebase = ["rebase", "-q", "--autostash", "-x", "false", "HEAD~1"];
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&lib)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args([&editor[..], &rebase].concat())
            .output()
            .unwrap();
        assert!(!output.status.success(), "should stop at `false`");
        assert!(!check_worktree_files(&f.wt).await.unwrap().has_modified);
        assert_eq!(
            f.kept().await,
            "submodule libs/lib has a rebase in progress"
        );
        // Also if only the repository is left.
        fs::rename(&lib, f.path("moved")).unwrap();
        assert!(f.kept().await.contains("libs/lib has a rebase in progress"));
        fs::rename(f.path("moved"), &lib).unwrap();
        git(&lib, &["rebase", "--abort"]);
        assert!(f.kept().await.contains("libs/lib has uncommitted changes"));
        git(&lib, &["checkout", "-q", "base"]);
        assert!(f.may_go().await);
    }

    #[tokio::test]
    async fn test_worktrees_of_a_submodule() {
        let f = Fixture::new();
        let lib = f.wt.join("libs/lib");
        let other = f.path("other");
        let other = other.to_str().unwrap();
        git(&lib, &["worktree", "add", "-q", "--detach", other]);
        assert_eq!(
            f.kept().await,
            "submodule libs/lib has worktrees of its own"
        );
        git(&lib, &["worktree", "remove", other]);
        assert!(f.may_go().await);
    }

    /// Left by a commit without the submodule, and ignored.
    #[tokio::test]
    async fn test_checkout_of_a_dropped_submodule() {
        let f = Fixture::new();
        let lib = f.wt.join("libs/lib");
        git(&f.wt, &["rm", "-q", "--cached", "libs/lib"]);
        git(&f.wt, &["rm", "-q", "-f", ".gitmodules"]);
        fs::write(f.wt.join(".gitignore"), "libs/").unwrap();
        git(&f.wt, &["add", ".gitignore"]);
        git(&f.wt, &["commit", "-q", "-m", "drop"]);
        assert!(f.may_go().await);
        for (dir, name) in [(&lib, "libs/lib"), (&lib.join("deep"), "libs/lib/deep")] {
            // Hidden from the status of `libs/lib` too.
            git(&lib, &["config", "submodule.deep.ignore", "all"]);
            fs::write(dir.join("base"), "changed").unwrap();
            assert!(!check_worktree_files(&f.wt).await.unwrap().has_modified);
            let reason = f.kept().await;
            assert!(
                reason.contains("uncommitted changes (1 modified)"),
                "{name}: {reason}"
            );
            git(dir, &["checkout", "-q", "base"]);
        }
        assert!(f.may_go().await);
    }

    /// The submodule's repository still names the path, but it isn't there any more.
    #[tokio::test]
    async fn test_path_of_a_dropped_submodule() {
        let f = Fixture::new();
        let lib = f.wt.join("libs/lib");
        git(&f.wt, &["rm", "-q", "--cached", "libs/lib"]);
        git(&f.wt, &["rm", "-q", "-f", ".gitmodules"]);
        fs::write(f.wt.join(".gitignore"), "libs/").unwrap();
        git(&f.wt, &["add", ".gitignore"]);
        git(&f.wt, &["commit", "-q", "-m", "drop"]);

        // Its files are left without its `.git`.
        fs::remove_file(lib.join(".git")).unwrap();
        fs::write(lib.join("base"), "changed").unwrap();
        assert!(!check_worktree_files(&f.wt).await.unwrap().has_modified);
        let reason = "could not check submodule libs/lib: it has files but no .git";
        assert_eq!(f.kept().await, reason);
        // They became files of the worktree.
        fs::remove_dir_all(lib.join("deep")).unwrap();
        git(&f.wt, &["add", "-f", "libs/lib"]);
        git(&f.wt, &["commit", "-q", "-m", "vendor"]);
        assert!(f.may_go().await);
        // Or one file.
        git(&f.wt, &["rm", "-q", "-r", "libs/lib"]);
        git(&f.wt, &["commit", "-q", "-m", "remove"]);
        fs::create_dir_all(lib.parent().unwrap()).unwrap();
        fs::write(&lib, "a file").unwrap();
        assert!(f.may_go().await);
        fs::remove_file(&lib).unwrap();

        // Another repository.
        git(&f.wt, &["clone", "-q", &url(&f.path("deep")), "libs/lib"]);
        assert!(f.may_go().await);
        commit(&lib, "unpushed");
        assert!(!check_worktree_files(&f.wt).await.unwrap().has_modified);
        assert!(f.kept().await.contains("submodule libs/lib has commits"));
        git(&lib, &["push", "-q", "origin", "HEAD:refs/heads/side"]);
        assert!(f.may_go().await);
        fs::write(lib.join("base"), "changed").unwrap();
        assert!(f.kept().await.contains("libs/lib has uncommitted changes"));
        git(&lib, &["checkout", "-q", "base"]);

        // The dropped submodule's repository is checked nevertheless.
        let aside = ["--git-dir=.", "--work-tree=.", "update-ref", "refs/heads/x"];
        let tree = ["--git-dir=.", "--work-tree=.", "commit-tree", "-m", "x"];
        let new = git(&f.lib_repo(), &[&tree[..], &["HEAD^{tree}"]].concat());
        git(&f.lib_repo(), &[&aside[..], &[&new]].concat());
        assert!(f.kept().await.contains("submodule libs/lib has commits"));
    }

    /// git was told not to look for changes in some files.
    #[tokio::test]
    async fn test_unwatched_files() {
        let f = Fixture::new();
        let lib = f.wt.join("libs/lib");
        for flag in ["assume-unchanged", "skip-worktree"] {
            git(&lib, &["update-index", &format!("--{flag}"), "base"]);
            fs::write(lib.join("base"), "changed").unwrap();
            assert!(!check_worktree_files(&lib).await.unwrap().has_modified);
            let reason = "submodule libs/lib has a file that git was told not to check for \
                          changes (base)";
            assert_eq!(f.kept().await, reason);
            git(&lib, &["update-index", &format!("--no-{flag}"), "base"]);
            git(&lib, &["checkout", "-q", "base"]);
            assert!(f.may_go().await);
        }
        // Files left out of a sparse checkout.
        let sparse = ["sparse-checkout", "set", "--no-cone", "/.gitmodules"];
        git(&lib, &sparse);
        assert!(!lib.join("base").exists());
        assert!(f.may_go().await);
    }

    /// The repository is in the checkout, and so are those of its submodules.
    #[tokio::test]
    async fn test_submodule_dropped_by_a_repository_in_the_checkout() {
        let f = Fixture::new();
        let (own, lib) = (f.wt.join("own"), url(&f.path("lib")));
        git(&f.wt, &["clone", "-q", "--recurse-submodules", &lib, "own"]);
        git(&f.wt, &["submodule", "--quiet", "add", &lib, "./own"]);
        commit_aside(&own.join("deep"), "side");
        git(&own, &["rm", "-q", "deep"]);
        git(&own, &["commit", "-q", "-m", "drop"]);
        git(&own, &["push", "-q", "origin", "HEAD:refs/heads/dropped"]);
        git(&f.wt, &["add", "own"]);
        git(&f.wt, &["commit", "-q", "-m", "own"]);
        assert!(!own.join("deep/.git").exists());
        assert!(f.kept().await.contains("submodule own/deep has commits"));
    }

    /// Paths that look like something else.
    #[tokio::test]
    async fn test_odd_paths() {
        let f = Fixture::new();
        for path in ["vendor/objects", "vendor/refs", "vendor/head", "build/a b"] {
            add_submodule(&f.wt, &f.path("deep"), path);
        }
        assert!(f.may_go().await);
        // `gru clean` would discard other changes in `build`.
        let sub = f.wt.join("build/a b");
        fs::write(sub.join("new"), "").unwrap();
        assert!(check_worktree_files(&f.wt).await.unwrap().only_ephemeral);
        assert!(f.kept().await.contains("build/a b has uncommitted changes"));
        fs::remove_file(sub.join("new")).unwrap();
        commit_aside(&f.wt.join("vendor/objects"), "side");
        assert!(f.kept().await.contains("vendor/objects has commits"));
    }
}
