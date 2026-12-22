//! Deletes the build output of Minions whose PR has merged, so it doesn't fill
//! the disk until someone runs `gru clean`. The rest of the worktree stays.
//!
//! `gru lab` looks for it every few minutes. A directory counts as build output
//! only if git ignores it, it has no tracked files, it isn't a symlink, and it
//! has a valid `CACHEDIR.TAG` (<https://bford.info/cachedir/>).

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::Mutex;

use crate::commands::lab::{host_for_repo, tprintln};
use crate::config::LabConfig;
use crate::minion_registry::{with_registry, MinionInfo, MinionRegistry};
use crate::workspace::Workspace;

const TAG_FILE: &str = "CACHEDIR.TAG";
const TAG_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// Time between two scans, and before a worktree is first looked at again.
const SCAN_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Longest time before a worktree is looked at again. An unmerged PR would
/// otherwise cost a GitHub call per scan for as long as its worktree exists.
const MAX_HOLD: Duration = Duration::from_secs(30 * 60);

fn git(checkout: &Path, args: &[&OsStr]) -> Result<Output> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(checkout)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    // With a broken `.git`, don't use a repository further up instead.
    if let Some(parent) = checkout.parent() {
        command.env("GIT_CEILING_DIRECTORIES", parent);
    }
    command.output().context("Failed to run git")
}

/// Runs `git ls-files -z` with `args` and returns the paths it lists.
fn ls_files(checkout: &Path, args: &[&OsStr]) -> Result<Vec<PathBuf>> {
    let mut all = ["--literal-pathspecs", "ls-files", "-z"]
        .map(OsStr::new)
        .to_vec();
    all.extend(args);
    let output = git(checkout, &all)?;
    if !output.status.success() {
        anyhow::bail!(
            "git ls-files failed in {}: {}",
            checkout.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    use std::os::unix::ffi::OsStrExt;
    Ok(output
        .stdout
        .split(|b| *b == 0)
        .filter(|path| !path.is_empty())
        .map(|path| PathBuf::from(OsStr::from_bytes(path)))
        .collect())
}

fn is_ignored(checkout: &Path, relative: &Path) -> Result<bool> {
    // `check-ignore` rejects `--literal-pathspecs`. It doesn't expand wildcards,
    // and `./` keeps a leading `:` from being special.
    let path = Path::new(".").join(relative);
    let args = ["check-ignore", "-q", "--"].map(OsStr::new);
    let output = git(checkout, &[&args[..], &[path.as_os_str()]].concat())?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!(
            "git check-ignore failed in {}: {}",
            checkout.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

/// Whether `path` is a real directory (not a symlink) with a valid
/// `CACHEDIR.TAG` file.
fn is_marked_dir(path: &Path) -> bool {
    let is = |path: &Path, check: fn(&std::fs::Metadata) -> bool| {
        std::fs::symlink_metadata(path).is_ok_and(|m| check(&m))
    };
    let tag = path.join(TAG_FILE);
    if !is(path, |m| m.is_dir()) || !is(&tag, |m| m.is_file()) {
        return false;
    }
    let mut start = [0; TAG_SIGNATURE.len()];
    std::fs::File::open(tag)
        .and_then(|mut file| file.read_exact(&mut start))
        .is_ok_and(|()| start == TAG_SIGNATURE)
}

/// The build output directories in `checkout`.
fn find_build_output(checkout: &Path) -> Result<Vec<PathBuf>> {
    // Canonical, because git compares GIT_CEILING_DIRECTORIES with real paths.
    let checkout = &checkout
        .canonicalize()
        .with_context(|| format!("Failed to resolve {}", checkout.display()))?;
    let list = ["--others", "--ignored", "--exclude-standard", "--directory"].map(OsStr::new);
    let mut found = Vec::new();
    for listed in ls_files(checkout, &list)? {
        // Without git's trailing slash, which would follow a symlink, and make
        // `check-ignore` apply a `.gitignore` in the directory to itself.
        let relative: PathBuf = listed.components().collect();
        let inside = relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)));
        let dir = checkout.join(&relative);
        if !inside || relative.as_os_str().is_empty() || !is_marked_dir(&dir) {
            continue;
        }
        // The list also has directories that git doesn't ignore as such, but
        // whose files are all ignored.
        let tracked = [OsStr::new("--"), relative.as_os_str()];
        if is_ignored(checkout, &relative)? && ls_files(checkout, &tracked)?.is_empty() {
            found.push(dir);
        }
    }
    Ok(found)
}

/// Deletes a directory from [`find_build_output`]. Its tag goes last, so if this
/// is interrupted, the next scan still recognizes what is left.
fn delete(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == TAG_FILE {
            continue;
        }
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    std::fs::remove_file(dir.join(TAG_FILE))?;
    std::fs::remove_dir(dir)
}

/// A Minion's worktree that nobody uses, whose PR may have merged.
#[derive(Debug, Clone, PartialEq)]
struct Candidate {
    minion_id: String,
    repo: String,
    pr: String,
    worktree: PathBuf,
    checkout: PathBuf,
    /// Whether the registry already says that the PR merged.
    merged: bool,
}

/// The worktrees under `work_dir` that belong to stopped Minions with a PR. One
/// that is also used by a Minion that is running, waiting for an answer, or
/// working on something else is left out.
fn candidates(entries: &[(String, MinionInfo)], work_dir: &Path) -> Vec<Candidate> {
    let Ok(real_work_dir) = work_dir.canonicalize() else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    entries
        .iter()
        .filter_map(|(id, info)| {
            let pr = info.pr.clone()?;
            if !info.is_managed_dir(work_dir) {
                return None;
            }
            let checkout = info.checkout_path();
            let real = checkout.canonicalize().ok()?;
            if !real.starts_with(&real_work_dir) || !checkout.join(".git").exists() {
                return None;
            }
            let usable = entries
                .iter()
                .map(|(_, other)| other)
                .filter(|other| other.worktree.starts_with(&info.worktree))
                .all(|other| {
                    let same_work = match &other.pr {
                        Some(other_pr) => *other_pr == pr && other.repo == info.repo,
                        None => !other.has_pr_monitoring_lifecycle(),
                    };
                    same_work && !other.waits_for_answer() && !other.is_running()
                });
            (usable && seen.insert(real)).then(|| Candidate {
                minion_id: id.clone(),
                repo: info.repo.clone(),
                pr,
                worktree: info.worktree.clone(),
                checkout,
                merged: info.pr_merged,
            })
        })
        .collect()
}

/// Deletes the build output of a candidate whose PR has merged, while holding
/// the locks of its Minions so that none can start. Returns what was deleted,
/// relative to the checkout. A directory that can't be deleted is logged.
fn clean(candidate: &Candidate) -> Result<Vec<PathBuf>> {
    let _locks = match crate::commands::clean::lock_idle_owners(&candidate.worktree) {
        Ok(locks) => locks,
        Err(e) => {
            log::debug!("Keeping the build output of {}: {e:#}", candidate.minion_id);
            return Ok(Vec::new());
        }
    };
    // Things may have changed since the scan.
    let entries = MinionRegistry::load(None)?.list();
    let unchanged = candidates(&entries, Workspace::global()?.work())
        .iter()
        .any(|c| {
            (&c.checkout, &c.repo, &c.pr) == (&candidate.checkout, &candidate.repo, &candidate.pr)
        });
    if !unchanged {
        return Ok(Vec::new());
    }
    let root = candidate.checkout.canonicalize()?;
    let mut deleted = Vec::new();
    for dir in find_build_output(&root)? {
        match delete(&dir) {
            Ok(()) => deleted.push(dir.strip_prefix(&root).unwrap_or(&dir).to_path_buf()),
            Err(e) => log::warn!("⚠️  Failed to delete {}: {e}", dir.display()),
        }
    }
    Ok(deleted)
}

/// Worktrees not to look at again before a certain time, because their PR
/// wasn't merged or something failed. The key includes [`Candidate::merged`], so
/// a worktree is looked at right away once the registry says the PR merged.
type Holds = HashMap<(PathBuf, bool), (Instant, Duration)>;

fn hold(holds: &mut Holds, key: (PathBuf, bool), now: Instant) {
    let delay = match holds.get(&key) {
        Some((_, last)) => (*last * 2).min(MAX_HOLD),
        None => SCAN_INTERVAL,
    };
    holds.insert(key, (now + delay, delay));
}

async fn is_merged(config: &LabConfig, candidate: &Candidate) -> Result<bool> {
    if candidate.merged {
        return Ok(true);
    }
    let (owner, repo) = candidate
        .repo
        .split_once('/')
        .with_context(|| format!("Malformed repo '{}'", candidate.repo))?;
    let host = host_for_repo(config, &candidate.repo)
        .unwrap_or_else(|| crate::github::infer_github_host(owner, Some(config)));
    let number = candidate
        .pr
        .parse()
        .with_context(|| format!("Malformed PR number '{}'", candidate.pr))?;
    crate::github::is_pr_merged_via_cli(owner, repo, &host, number).await
}

/// Checks one candidate. Returns whether it is done with, rather than to be
/// looked at again later.
async fn process(config: &LabConfig, candidate: &Candidate) -> Result<bool> {
    if !is_merged(config, candidate).await? {
        return Ok(false);
    }
    // Deleting gigabytes takes a while. Unlike a blocking task of the runtime,
    // a plain thread doesn't keep the Lab from exiting meanwhile.
    let (tx, rx) = tokio::sync::oneshot::channel();
    let job = candidate.clone();
    std::thread::spawn(move || {
        let _ = tx.send(clean(&job));
    });
    let deleted = rx.await.context("The cleanup thread panicked")??;
    if deleted.is_empty() {
        return Ok(false);
    }
    let names: Vec<_> = deleted.iter().map(|d| d.display().to_string()).collect();
    tprintln!(
        "🧹 Deleted the build output of {} ({}): PR #{} in {} has merged",
        candidate.minion_id,
        names.join(", "),
        candidate.pr,
        candidate.repo
    );
    Ok(true)
}

async fn scan(config: &LabConfig, holds: &mut Holds) -> Result<()> {
    let found = with_registry(|registry| {
        let entries = registry.list();
        Ok(candidates(&entries, Workspace::global()?.work()))
    })
    .await?;
    holds.retain(|(checkout, _), _| found.iter().any(|c| c.checkout == *checkout));

    for candidate in &found {
        let key = (candidate.checkout.clone(), candidate.merged);
        if holds.get(&key).is_some_and(|(at, _)| Instant::now() < *at) {
            continue;
        }
        let checkout = candidate.checkout.clone();
        let output = tokio::task::spawn_blocking(move || find_build_output(&checkout)).await?;
        let done = match output {
            Ok(dirs) if dirs.is_empty() => Ok(true),
            Ok(_) => process(config, candidate).await,
            Err(e) => Err(e),
        };
        match done {
            Ok(true) => {
                holds.remove(&key);
            }
            Ok(false) => hold(holds, key, Instant::now()),
            Err(e) => {
                log::warn!(
                    "⚠️  Failed to clean up the build output of {}: {e:#}",
                    candidate.minion_id
                );
                hold(holds, key, Instant::now());
            }
        }
    }
    Ok(())
}

/// Runs the scans in the background of `gru lab`.
pub(crate) struct Cleaner {
    config: LabConfig,
    holds: Arc<Mutex<Holds>>,
    last_scan: Option<Instant>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Cleaner {
    pub(crate) fn new(config: &LabConfig) -> Self {
        Self {
            config: config.clone(),
            holds: Arc::default(),
            last_scan: None,
            task: None,
        }
    }

    /// Starts a scan if it is time for one and the last one has finished.
    pub(crate) fn tick(&mut self) {
        let waiting = self.last_scan.is_some_and(|t| t.elapsed() < SCAN_INTERVAL);
        let busy = self.task.as_ref().is_some_and(|t| !t.is_finished());
        if !self.config.daemon.clean_build_output || waiting || busy {
            return;
        }
        self.last_scan = Some(Instant::now());
        let (config, holds) = (self.config.clone(), self.holds.clone());
        self.task = Some(tokio::spawn(async move {
            if let Err(e) = scan(&config, &mut *holds.lock().await).await {
                log::warn!("⚠️  Failed to look for build output to delete: {e:#}");
            }
        }));
    }
}

impl Drop for Cleaner {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::minion_registry::{test_support, MinionMode, OrchestrationPhase};
    use std::fs;

    fn run_git(dir: &Path, args: &[&str]) {
        let args: Vec<_> = args.iter().map(OsStr::new).collect();
        let output = git(dir, &args).unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    }

    fn write(path: &Path, contents: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn mark(dir: &Path) {
        write(&dir.join(TAG_FILE), TAG_SIGNATURE);
        write(&dir.join("debug/deps/lib.o"), b"object");
    }

    /// A repository with a tracked file, an uncommitted one, and build output in
    /// `target` and `sub/target`.
    fn checkout(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        run_git(dir, &["init", "-q"]);
        write(&dir.join(".gitignore"), b"target\n/out\n/linked\n/.env\n");
        write(&dir.join("src/main.rs"), b"fn main() {}");
        run_git(dir, &["add", ".gitignore", "src/main.rs"]);
        write(&dir.join("draft.rs"), b"draft");
        write(&dir.join(".env"), b"secret");
        mark(&dir.join("target"));
        mark(&dir.join("sub/target"));
    }

    #[test]
    fn test_find_build_output() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let dir = root.join("repo");
        checkout(&dir);
        let all = vec![dir.join("sub/target"), dir.join("target")];
        let find = || {
            let mut found = find_build_output(&dir).unwrap();
            found.sort();
            found
        };
        assert_eq!(find(), all);

        // Ignored without a tag, or with something else by that name.
        write(&dir.join("out/result"), b"");
        assert_eq!(find(), all);
        write(
            &dir.join("out").join(TAG_FILE),
            b"not a signature, but long enough for it",
        );
        assert_eq!(find(), all);
        fs::remove_file(dir.join("out").join(TAG_FILE)).unwrap();
        std::os::unix::fs::symlink(
            dir.join("target").join(TAG_FILE),
            dir.join("out").join(TAG_FILE),
        )
        .unwrap();
        assert_eq!(find(), all, "the tag is a symlink");

        // Names that would be special in a pathspec.
        for name in [":(top)x/target", "a*[b]/target"] {
            mark(&dir.join(name));
            assert!(find().contains(&dir.join(name)), "{name}");
            fs::remove_dir_all(dir.join(name)).unwrap();
        }

        // A symlink to a marked directory.
        mark(&root.join("elsewhere"));
        std::os::unix::fs::symlink(root.join("elsewhere"), dir.join("linked")).unwrap();
        assert_eq!(find(), all);

        // Marked, but not ignored; its own .gitignore covers only its contents.
        mark(&dir.join("cache"));
        assert_eq!(find(), all);
        write(&dir.join("cache/.gitignore"), b"*\n");
        assert_eq!(find(), all);

        // A tracked file, which may be deleted from the working copy.
        run_git(&dir, &["add", "-f", "sub/target/debug/deps/lib.o"]);
        assert_eq!(find(), [dir.join("target")]);
        fs::remove_file(dir.join("sub/target/debug/deps/lib.o")).unwrap();
        assert_eq!(find(), [dir.join("target")]);
    }

    #[test]
    fn test_find_build_output_uses_no_outer_repository() {
        let tmp = tempfile::tempdir().unwrap();
        run_git(tmp.path(), &["init", "-q"]);
        write(&tmp.path().join(".gitignore"), b"target\n");
        let inner = tmp.path().join("inner");
        mark(&inner.join("target"));
        fs::create_dir(inner.join(".git")).unwrap();
        assert!(find_build_output(&inner).is_err());
    }

    #[test]
    fn test_delete_does_not_follow_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let (target, other) = (tmp.path().join("target"), tmp.path().join("other"));
        mark(&target);
        mark(&other);
        std::os::unix::fs::symlink(&other, target.join("link")).unwrap();
        delete(&target).unwrap();
        assert!(!target.exists());
        assert!(other.join("debug/deps/lib.o").exists());
    }

    #[tokio::test]
    async fn test_cleaner_scans_only_if_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let mut config = LabConfig::default();
        config.daemon.clean_build_output = false;
        let mut cleaner = Cleaner::new(&config);
        cleaner.tick();
        assert!(cleaner.task.is_none());

        // A scan that isn't due yet, then one that is.
        config.daemon.clean_build_output = true;
        let mut cleaner = Cleaner::new(&config);
        cleaner.last_scan = Some(Instant::now());
        cleaner.tick();
        assert!(cleaner.task.is_none());
        cleaner.last_scan = None;
        cleaner.tick();
        // Aborted before it runs: this test's runtime has a single thread.
        assert!(cleaner.task.is_some() && cleaner.last_scan.is_some());
    }

    #[test]
    fn test_hold_grows_up_to_the_maximum() {
        let (mut holds, now) = (Holds::new(), Instant::now());
        let key = (PathBuf::from("/x"), false);
        let delays: Vec<_> = (0..5)
            .map(|_| {
                hold(&mut holds, key.clone(), now);
                (holds[&key].0 - now).as_secs() / 60
            })
            .collect();
        assert_eq!(delays, [5, 10, 20, 30, 30]);
    }

    #[test]
    fn test_candidates() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        let minion = |name: &str, pr: Option<&str>| {
            let mut info = test_support::minion_info();
            info.repo = "o/r".to_string();
            info.worktree = work.join("o/r").join(name);
            info.pr = pr.map(str::to_string);
            info.set_phase(OrchestrationPhase::Completed);
            fs::create_dir_all(info.worktree.join("checkout/.git")).unwrap();
            info
        };
        let found = |infos: &[&MinionInfo]| {
            let entries: Vec<_> = infos
                .iter()
                .enumerate()
                .map(|(i, info)| (format!("M{i:03}"), (*info).clone()))
                .collect();
            candidates(&entries, &work).len()
        };
        let done = minion("a", Some("7"));
        assert_eq!(found(&[&done]), 1);
        assert_eq!(found(&[&minion("b", None)]), 0, "no PR");

        let mut running = done.clone();
        running.pid = Some(std::process::id());
        running.pid_start_time = crate::minion_registry::get_process_start_time(std::process::id());
        assert_eq!(found(&[&running]), 0);
        let mut waiting = done.clone();
        waiting.set_phase(OrchestrationPhase::Waiting);
        assert_eq!(found(&[&waiting]), 0);

        // Other Minions on the same worktree.
        assert_eq!(found(&[&done, &done]), 1, "only once");
        assert_eq!(found(&[&done, &running]), 0);
        assert_eq!(found(&[&done, &waiting]), 0);
        assert_eq!(found(&[&done, &minion("a", Some("8"))]), 0);
        assert_eq!(found(&[&done, &minion("a", None)]), 0);
        let mut review = minion("a", None);
        review.command = "review".to_string();
        assert_eq!(found(&[&done, &review]), 1);
        assert_eq!(found(&[&done, &minion("ab", Some("8"))]), 2);

        // Not a worktree Gru made, or none any more.
        let mut borrowed = done.clone();
        borrowed.command = "prompt".to_string();
        borrowed.managed_checkout = Some(false);
        assert_eq!(found(&[&borrowed]), 0);
        let mut outside = done.clone();
        outside.worktree = tmp.path().join("elsewhere");
        fs::create_dir_all(outside.worktree.join("checkout/.git")).unwrap();
        assert_eq!(found(&[&outside]), 0);
        fs::remove_dir_all(done.worktree.join("checkout/.git")).unwrap();
        assert_eq!(found(&[&done]), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_scan_cleans_up_after_merge() {
        let test = "build_output::tests::test_scan_cleans_up_after_merge";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        std::env::set_var("PATH", format!("{}:/usr/bin:/bin", home.display()));
        fs::write(
            home.join("gh"),
            "#!/bin/sh\necho \"$*\" >> \"$HOME/gh.calls\"\ncat \"$HOME/state\"\n",
        )
        .unwrap();
        let calls = || {
            let calls = fs::read_to_string(home.join("gh.calls")).unwrap_or_default();
            calls.lines().count()
        };
        let worktree = home.join(".gru/work/o/r/minion/issue-42-M001");
        let repo = worktree.join("checkout");
        checkout(&repo);
        write(&worktree.join("events.jsonl"), b"{}");
        let mut info = test_support::minion_info();
        info.repo = "o/r".to_string();
        info.worktree = worktree.clone();
        info.pr = Some("7".to_string());
        info.mode = MinionMode::Stopped;
        info.set_phase(OrchestrationPhase::Completed);
        with_registry(move |reg| reg.register("M001".to_string(), info))
            .await
            .unwrap();
        let config = LabConfig::default();

        fs::write(home.join("state"), "OPEN").unwrap();
        let mut holds = Holds::new();
        scan(&config, &mut holds).await.unwrap();
        assert!(repo.join("target").exists(), "not merged");
        assert_eq!(calls(), 1);
        fs::write(home.join("state"), "MERGED").unwrap();
        scan(&config, &mut holds).await.unwrap();
        assert_eq!(calls(), 1, "asked only a moment ago");

        // Its process hasn't ended.
        let lock = crate::minion_lock::MinionLock::try_acquire("M001").unwrap();
        scan(&config, &mut Holds::new()).await.unwrap();
        assert_eq!(calls(), 2);
        assert!(repo.join("target").exists(), "locked");
        drop(lock);

        scan(&config, &mut Holds::new()).await.unwrap();
        assert!(!repo.join("target").exists());
        assert!(!repo.join("sub/target").exists());
        for kept in ["src/main.rs", "draft.rs", ".env", ".gitignore", ".git/HEAD"] {
            assert!(repo.join(kept).exists(), "{kept}");
        }
        assert!(worktree.join("events.jsonl").exists());

        let before = calls();
        scan(&config, &mut Holds::new()).await.unwrap();
        assert_eq!(calls(), before, "nothing left to clean up");

        // The registry knows that it merged.
        mark(&repo.join("target"));
        with_registry(|reg| reg.mark_pr_merged("o/r", "7"))
            .await
            .unwrap();
        scan(&config, &mut holds).await.unwrap();
        assert!(!repo.join("target").exists());
        assert_eq!(calls(), before);

        // One that can't be deleted doesn't keep the others. (Root could.)
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        mark(&repo.join("sub/target"));
        mark(&repo.join("target"));
        let stuck = repo.join("sub/target/debug");
        let mode = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
        fs::set_permissions(&stuck, mode(0o500)).unwrap();
        scan(&config, &mut Holds::new()).await.unwrap();
        fs::set_permissions(&stuck, mode(0o700)).unwrap();
        assert!(!repo.join("target").exists());
        assert!(is_marked_dir(&repo.join("sub/target")), "can be retried");
        scan(&config, &mut Holds::new()).await.unwrap();
        assert!(!repo.join("sub/target").exists());
    }
}
