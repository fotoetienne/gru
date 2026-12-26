//! Whether a worktree's submodules hold work that would be lost with it.
//!
//! git removes a worktree with submodules only with `--force`, and then checks
//! nothing itself. The submodules' repositories are deleted too: they are in
//! `modules` in the worktree's git directory, or in the checkout.

use super::{bare_git, check_worktree_files, has_git_entry, untracked_content_reason};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Checks the submodules of the worktree at `checkout`, also nested ones and
/// those that the checked-out commit doesn't have any more. Returns whether it
/// has any, so that git has to be forced, or else why the worktree has to stay.
pub(super) async fn check(checkout: &Path) -> Result<bool, String> {
    let unsure = |what: &Path, e: anyhow::Error| {
        format!("could not check submodule {}: {e:#}", what.display())
    };
    // Git directories, with the path or name of the submodule.
    let mut repos = BTreeMap::new();
    let mut checkouts = vec![(checkout.to_path_buf(), PathBuf::new())];
    while let Some((dir, parent)) = checkouts.pop() {
        let links = gitlinks(&dir)
            .await
            .map_err(|e| format!("could not look for submodules: {e:#}"))?;
        for Gitlink { path, listed } in links {
            let (sub, name) = (dir.join(&path), parent.join(&path));
            if !has_git_entry(&sub) {
                // Not initialized. `git status` doesn't show files in there.
                match untracked_content_reason(&sub, &sub).filter(|_| sub.exists()) {
                    Some(reason) => return Err(reason),
                    None => continue,
                }
            }
            if !listed {
                return Err(format!(
                    "{} is a repository of its own that .gitmodules doesn't list, so its files \
                     may exist nowhere else",
                    name.display()
                ));
            }
            // First, as it fails if git would use the repository around it.
            let repo = git_dir(&sub).await.map_err(|e| unsure(&name, e))?;
            // The status of the worktree leaves out what the submodule's own
            // configuration ignores (`status.showUntrackedFiles`, and `ignore` of
            // nested submodules).
            let status = check_worktree_files(&sub)
                .await
                .map_err(|e| unsure(&name, e))?;
            if status.has_modified {
                return Err(format!(
                    "submodule {} has uncommitted changes ({})",
                    name.display(),
                    status.summary()
                ));
            }
            repos.insert(repo, name.clone());
            checkouts.push((sub, name));
        }
    }

    let modules = git_dir(checkout)
        .await
        .map_err(|e| format!("could not look for submodules: {e:#}"))?
        .join("modules");
    let stored = repositories(&modules).map_err(|e| {
        format!(
            "could not look for submodules in {}: {e}",
            modules.display()
        )
    })?;
    for (repo, name) in stored {
        repos.entry(repo).or_insert(name);
    }
    for (repo, name) in &repos {
        if has_unpushed_commits(repo)
            .await
            .map_err(|e| unsure(name, e))?
        {
            return Err(format!(
                "submodule {} has commits that aren't on any remote branch",
                name.display()
            ));
        }
    }
    // git goes by the directory, even if it is empty.
    Ok(!repos.is_empty() || modules.is_dir())
}

/// A repository that is recorded in the index of the one around it.
struct Gitlink {
    /// Relative to the checkout.
    path: PathBuf,
    /// Whether `.gitmodules` has it.
    listed: bool,
}

async fn gitlinks(checkout: &Path) -> Result<Vec<Gitlink>> {
    let index = output(git(checkout, &["ls-files", "--stage", "-z"])).await?;
    // "<mode> <object> <stage>\t<path>"
    let paths: Vec<&[u8]> = index
        .split(|b| *b == 0)
        .filter(|entry| entry.starts_with(b"160000 "))
        .filter_map(|entry| entry.splitn(2, |b| *b == b'\t').nth(1))
        .collect();
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut list = git(checkout, &["config", "--file", ".gitmodules", "--null"]);
    list.args(["--get-regexp", r"^submodule\..*\.path$"]);
    let list = list.output().await.context("failed to run `git config`")?;
    // 1: there are none, or there is no such file.
    if !list.status.success() && list.status.code() != Some(1) {
        let stderr = String::from_utf8_lossy(&list.stderr);
        anyhow::bail!("can't read .gitmodules: {}", stderr.trim());
    }
    // "<key>\n<path>"
    let listed: Vec<&[u8]> = list
        .stdout
        .split(|b| *b == 0)
        .filter_map(|entry| entry.splitn(2, |b| *b == b'\n').nth(1))
        .collect();
    let links = paths.into_iter().map(|path| Gitlink {
        path: PathBuf::from(OsStr::from_bytes(path)),
        listed: listed.contains(&path),
    });
    Ok(links.collect())
}

/// The repositories in the `modules` directory of a git directory, and in those
/// of the repositories found, with the names of their submodules. A name may
/// have slashes.
fn repositories(modules: &Path) -> std::io::Result<Vec<(PathBuf, PathBuf)>> {
    let mut found = Vec::new();
    let mut dirs = vec![(modules.to_path_buf(), PathBuf::new())];
    while let Some((dir, parent)) = dirs.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let (path, name) = (entry.path(), parent.join(entry.file_name()));
            // Either one, so that a broken repository isn't overlooked.
            let is_repo = ["HEAD", "objects"]
                .iter()
                .any(|file| path.join(file).symlink_metadata().is_ok());
            if is_repo {
                dirs.push((path.join("modules"), name.clone()));
                found.push((path, name));
            } else {
                dirs.push((path, name));
            }
        }
    }
    Ok(found)
}

/// Whether the repository has commits that aren't known to be on a remote: on a
/// branch, a detached `HEAD` or in the stash. There is no PR to go by, so the
/// remote-tracking branches decide, also for the Lab.
///
/// Tags don't count either way. Fetched ones needn't be on any branch, and can't
/// be told from local ones.
async fn has_unpushed_commits(repo: &Path) -> Result<bool> {
    // Named explicitly, or git fails if the submodule's work tree is gone.
    let mut command = git(repo, &["--git-dir=.", "--work-tree=.", "rev-list"]);
    command.args(["--max-count=1", "--exclude=refs/tags/*", "--all"]);
    command.args(["--not", "--remotes"]);
    // In a shallow clone, the checked-out commit may be on no branch git knows.
    // Those whose parents are missing were fetched, though.
    match std::fs::read_to_string(repo.join("shallow")) {
        Ok(fetched) => {
            command.args(fetched.lines());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("can't read its list of shallow commits"),
    }
    Ok(!output(command).await?.is_empty())
}

async fn git_dir(checkout: &Path) -> Result<PathBuf> {
    let out = output(git(checkout, &["rev-parse", "--absolute-git-dir"])).await?;
    let path = out.strip_suffix(b"\n").unwrap_or(&out);
    Ok(PathBuf::from(OsStr::from_bytes(path)))
}

/// A git command in `dir`. If that has a broken `.git`, git fails, instead of
/// using a repository further up.
fn git(dir: &Path, args: &[&str]) -> Command {
    let mut command = bare_git(dir, args);
    if let Some(parent) = dir.parent() {
        command.env("GIT_CEILING_DIRECTORIES", parent);
    }
    command
}

async fn output(mut command: Command) -> Result<Vec<u8>> {
    let output = command.output().await.context("failed to run git")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("{}", stderr.trim());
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

        async fn kept(&self) -> String {
            check(&self.wt).await.unwrap_err()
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
        assert_eq!(check(&f.wt).await, Ok(true));
        assert_eq!(check(&f.path("main")).await, Ok(false), "has none");

        for (sub, name) in [("libs/lib", "libs/lib"), ("libs/lib/deep", "libs/lib/deep")] {
            let sub = f.wt.join(sub);
            commit_aside(&sub, "side");
            let reason = format!("submodule {name} has commits that aren't on any remote branch");
            assert_eq!(f.kept().await, reason);
            git(&sub, &["push", "-q", "origin", "side"]);
            assert_eq!(check(&f.wt).await, Ok(true));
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
        assert_eq!(check(&f.wt).await, Ok(true));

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
        assert_eq!(check(&f.wt).await, Ok(true));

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
        assert_eq!(check(&f.wt).await, Ok(true));

        // No repository, or a broken one: git would use the one around it.
        let link = fs::read(lib.join(".git")).unwrap();
        fs::remove_file(lib.join(".git")).unwrap();
        assert!(is_clean().await);
        assert!(f.kept().await.contains("libs/lib holds files"));
        fs::create_dir(lib.join(".git")).unwrap();
        assert!(f
            .kept()
            .await
            .contains("could not check submodule libs/lib"));
        fs::remove_dir(lib.join(".git")).unwrap();
        fs::write(lib.join(".git"), link).unwrap();
        assert_eq!(check(&f.wt).await, Ok(true));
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
        assert_eq!(check(&f.wt).await, Ok(true));
        commit_aside(&own, "side");
        assert!(f.kept().await.contains("submodule own has commits"));
        git(&own, &["push", "-q", "origin", "side"]);
        assert_eq!(check(&f.wt).await, Ok(true));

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
        assert_eq!(check(&f.wt).await, Ok(true));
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

        assert_eq!(check(&f.wt).await, Ok(true));
        commit_aside(&sub, "side");
        assert!(f.kept().await.contains("submodule shallow has commits"));
    }
}
