//! Deletes the build output of Minions whose PR has merged, so it doesn't fill
//! the disk while the rest of the worktree stays.
//!
//! `gru lab` looks for it every few minutes, after [`crate::worktree_cleanup`]
//! has removed the worktrees it can. A directory counts as build output
//! only if git ignores it, it has no tracked files, it isn't a symlink, and it
//! has a valid `CACHEDIR.TAG` (<https://bford.info/cachedir/>).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use tokio::sync::Mutex;

use crate::commands::lab::tprintln;
use crate::config::{HostRegistry, LabConfig};
use crate::minion_lock::CleanBarrier;
use crate::minion_registry::{with_registry, MinionInfo, MinionRegistry};
use crate::workspace::Workspace;
use crate::worktree_cleanup;

const TAG_FILE: &str = "CACHEDIR.TAG";
const TAG_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// Time between two scans, and before a worktree is first looked at again.
const SCAN_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Longest time before a worktree is looked at again. An unmerged PR would
/// otherwise cost a GitHub call per scan for as long as its worktree exists.
const MAX_HOLD: Duration = Duration::from_secs(30 * 60);

pub(crate) fn git(checkout: &Path, args: &[&OsStr]) -> Result<Output> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(checkout)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR");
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

const OPEN_DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// A directory held open, so that replacing its path (with a symlink, for
/// example) doesn't change what is checked and deleted.
#[derive(Debug)]
struct BuildDir {
    /// Relative to the checkout.
    path: PathBuf,
    parent: OwnedFd,
    dir: OwnedFd,
}

impl BuildDir {
    /// Opens `path` in `checkout`, one component at a time. Fails if one of them
    /// is a symlink.
    fn open(checkout: &Path, path: &Path) -> std::io::Result<Self> {
        let mut parent = None;
        let mut dir = rustix::fs::open(checkout, OPEN_DIR, Mode::empty())?;
        for component in path.components() {
            let Component::Normal(name) = component else {
                return Err(std::io::ErrorKind::InvalidInput.into());
            };
            let child = rustix::fs::openat(&dir, name, OPEN_DIR, Mode::empty())?;
            parent = Some(std::mem::replace(&mut dir, child));
        }
        Ok(Self {
            path: path.to_path_buf(),
            parent: parent.ok_or(std::io::ErrorKind::InvalidInput)?,
            dir,
        })
    }

    /// Whether it has a valid `CACHEDIR.TAG` that is a regular file.
    fn is_marked(&self) -> bool {
        // Non-blocking, in case it is a pipe.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let Ok(tag) = rustix::fs::openat(&self.dir, TAG_FILE, flags, Mode::empty()) else {
            return false;
        };
        let mut tag = std::fs::File::from(tag);
        let mut start = [0; TAG_SIGNATURE.len()];
        tag.metadata().is_ok_and(|m| m.is_file())
            && tag.read_exact(&mut start).is_ok()
            && start == TAG_SIGNATURE
    }

    /// Whether its path in `checkout` still leads to this directory.
    fn is_in_place(&self, checkout: &Path) -> bool {
        let id = |dir: &OwnedFd| rustix::fs::fstat(dir).map(|s| (s.st_dev, s.st_ino));
        Self::open(checkout, &self.path)
            .is_ok_and(|now| matches!((id(&now.dir), id(&self.dir)), (Ok(a), Ok(b)) if a == b))
    }

    /// Deletes the directory. Its tag goes last, so if this is interrupted, the
    /// next scan still recognizes what is left.
    fn delete(&self) -> std::io::Result<()> {
        delete_contents(&self.dir, Some(TAG_FILE))?;
        rustix::fs::unlinkat(&self.dir, TAG_FILE, AtFlags::empty())?;
        // Only succeeds for an empty directory.
        let name = self.path.file_name().unwrap_or_default();
        Ok(rustix::fs::unlinkat(
            &self.parent,
            name,
            AtFlags::REMOVEDIR,
        )?)
    }
}

/// Deletes everything in `dir` except `keep`, without following symlinks.
fn delete_contents(dir: &OwnedFd, keep: Option<&str>) -> std::io::Result<()> {
    let entries = rustix::fs::Dir::read_from(dir)?.collect::<Result<Vec<_>, _>>()?;
    for entry in entries {
        let name = entry.file_name();
        if [".", ".."]
            .iter()
            .chain(&keep)
            .any(|n| name.to_bytes() == n.as_bytes())
        {
            continue;
        }
        let mut kind = entry.file_type();
        if kind == FileType::Unknown {
            let stat = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            kind = FileType::from_raw_mode(stat.st_mode);
        }
        if kind == FileType::Directory {
            let child = rustix::fs::openat(dir, name, OPEN_DIR, Mode::empty())?;
            delete_contents(&child, None)?;
            rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR)?;
        } else {
            rustix::fs::unlinkat(dir, name, AtFlags::empty())?;
        }
    }
    Ok(())
}

/// Adds `path` to `found` if it is marked, or else the topmost marked
/// directories below it. Leaves out symlinks and other repositories.
fn find_marked(checkout: &Path, path: PathBuf, found: &mut BTreeSet<PathBuf>) {
    let mut pending = vec![path];
    while let Some(path) = pending.pop() {
        let full = checkout.join(&path);
        let exists = |name| full.join(name).symlink_metadata().is_ok();
        if exists(".git") {
            continue;
        }
        if exists(TAG_FILE) && BuildDir::open(checkout, &path).is_ok_and(|dir| dir.is_marked()) {
            found.insert(path);
            continue;
        }
        // One that can't be read is left alone.
        for entry in std::fs::read_dir(&full).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                pending.push(path.join(entry.file_name()));
            }
        }
    }
}

/// The build output directories in `checkout`, which must be a canonical path.
fn find_build_output(checkout: &Path) -> Result<Vec<BuildDir>> {
    let list = ["--others", "--ignored", "--exclude-standard", "--directory"].map(OsStr::new);
    // Git lists only the topmost ignored directories.
    let mut marked = BTreeSet::new();
    for listed in ls_files(checkout, &list)? {
        // Without git's trailing slash, which would follow a symlink, and make
        // `check-ignore` apply a `.gitignore` in the directory to itself.
        let path: PathBuf = listed.components().collect();
        let is_dir = checkout
            .join(&path)
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir());
        if is_dir && path.components().all(|c| matches!(c, Component::Normal(_))) {
            find_marked(checkout, path, &mut marked);
        }
    }
    let mut found = Vec::new();
    for path in marked {
        // Opened before the checks below, which go by its path.
        let Ok(dir) = BuildDir::open(checkout, &path) else {
            continue;
        };
        // The list also has directories that git doesn't ignore as such, but
        // whose files are all ignored.
        let tracked = [OsStr::new("--"), path.as_os_str()];
        if dir.is_marked()
            && is_ignored(checkout, &path)?
            && ls_files(checkout, &tracked)?.is_empty()
            && dir.is_in_place(checkout)
        {
            found.push(dir);
        }
    }
    Ok(found)
}

/// A checkout with the repo and number of its PR.
pub(crate) type PrKey = (PathBuf, String, String);

/// A Minion's worktree that nobody uses, whose PR may have merged.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Candidate {
    /// The Minion it was made for.
    pub(crate) minion_id: String,
    pub(crate) repo: String,
    pub(crate) pr: String,
    pub(crate) branch: String,
    /// The Minion directory, or in the legacy layout the checkout.
    pub(crate) worktree: PathBuf,
    pub(crate) checkout: PathBuf,
    /// The checkout is gone, but not the Minion directory: a removal ended early.
    pub(crate) leftover: bool,
    /// The Lab still has to remove a label from the PR or the issue.
    pub(crate) labels_left: bool,
    /// Whether the registry already says that the PR merged.
    pub(crate) merged: bool,
}

impl Candidate {
    pub(crate) fn key(&self) -> PrKey {
        (self.checkout.clone(), self.repo.clone(), self.pr.clone())
    }

    /// The same checkout with the same PR in newer `candidates`.
    pub(crate) fn find_in<'a>(&self, candidates: &'a [Candidate]) -> Option<&'a Candidate> {
        candidates
            .iter()
            .find(|c| c.key() == self.key() && c.leftover == self.leftover)
    }
}

/// The worktrees under `work_dir` that belong to stopped Minions with a PR. One
/// that is also used by a Minion that is running, waiting for an answer, or
/// working on something else is left out.
pub(crate) fn candidates(entries: &[(String, MinionInfo)], work_dir: &Path) -> Vec<Candidate> {
    let Ok(real_work_dir) = work_dir.canonicalize() else {
        return Vec::new();
    };
    let is_there = |path: &Path| path.symlink_metadata().is_ok();
    // The checkout of each entry's worktree.
    let checkouts: Vec<_> = entries
        .iter()
        .map(|(_, info)| {
            let checkout = info.checkout_path();
            if checkout.join(".git").exists() {
                return Some((checkout, false));
            }
            // Of a checkout that lost only its `.git`, the files may be wanted.
            let checkout = info.worktree.join("checkout");
            (!is_there(&info.worktree.join(".git")) && !is_there(&checkout))
                .then_some((checkout, true))
        })
        .collect();
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for ((_, info), checkout) in entries.iter().zip(&checkouts) {
        let (Some(pr), Some((checkout, leftover))) = (&info.pr, checkout) else {
            continue;
        };
        if !info.is_managed_dir(work_dir) {
            continue;
        }
        let place = if *leftover { &info.worktree } else { checkout };
        let Ok(real) = place.canonicalize() else {
            continue;
        };
        if !real.starts_with(&real_work_dir) {
            continue;
        }
        let shares = |other: &Option<(PathBuf, bool)>| {
            other.as_ref().is_some_and(|(other, _)| other == checkout)
        };
        let usable = entries
            .iter()
            .zip(&checkouts)
            .filter(|((_, other), c)| other.worktree.starts_with(&info.worktree) || shares(c))
            .all(|((_, other), _)| {
                let same_work = match &other.pr {
                    Some(other_pr) => other_pr == pr && other.repo == info.repo,
                    None => !other.has_pr_monitoring_lifecycle(),
                };
                same_work && !other.waits_for_answer() && !other.is_running()
            });
        if !usable || !seen.insert(real) {
            continue;
        }
        let owners: Vec<_> = entries
            .iter()
            .zip(&checkouts)
            .filter(|((_, other), c)| shares(c) && other.is_managed_dir(work_dir))
            .map(|(entry, _)| entry)
            .collect();
        // `gru review` and others may have used it too. A directory's name can
        // be a branch that only looks like the ID of a Minion elsewhere.
        let is_named = |id: &str| {
            let name = info.worktree.file_name().and_then(|name| name.to_str());
            name.is_some_and(|name| name == id || name.ends_with(&format!("-{id}")))
        };
        let Some((owner_id, owner)) = owners
            .iter()
            .min_by_key(|(id, other)| (!is_named(id), other.started_at))
        else {
            continue;
        };
        // An entry that has the checkout itself knows better than one that
        // took its name, `checkout`, for the newer layout.
        let legacy = owners.iter().any(|(_, other)| other.worktree == *checkout);
        found.push(Candidate {
            minion_id: owner_id.clone(),
            repo: info.repo.clone(),
            pr: pr.clone(),
            branch: owner.branch.clone(),
            worktree: if legacy { checkout } else { &info.worktree }.clone(),
            checkout: checkout.clone(),
            leftover: *leftover,
            labels_left: owners
                .iter()
                .any(|(_, other)| other.ci_refusal.is_some() || other.waiting_label_left),
            merged: owners.iter().any(|(_, other)| other.pr_merged),
        });
    }
    found
}

/// Deletes the build output of a candidate whose PR has merged, while holding
/// the locks of its Minions so that none can start. Returns what was deleted,
/// relative to the checkout. A directory that can't be deleted is logged.
fn clean(candidate: &Candidate) -> Result<Vec<PathBuf>> {
    // Keeps `gru prompt` and `gru review`, which use a new Minion ID, from
    // starting in this checkout until this is done, and waits for any that are
    // about to register.
    let workspace = Workspace::global()?;
    let _barrier = CleanBarrier::enter_clean_in_dir(workspace.state())?;
    let _locks = match crate::commands::clean::lock_idle_owners(&candidate.worktree) {
        Ok(locks) => locks,
        Err(e) => {
            log::debug!("Keeping the build output of {}: {e:#}", candidate.minion_id);
            return Ok(Vec::new());
        }
    };
    // Things may have changed since the scan.
    let entries = MinionRegistry::load(None)?.list();
    if candidate
        .find_in(&candidates(&entries, workspace.work()))
        .is_none()
    {
        return Ok(Vec::new());
    }
    let root = candidate.checkout.canonicalize()?;
    let mut deleted = Vec::new();
    for dir in find_build_output(&root)? {
        match dir.delete() {
            Ok(()) => deleted.push(dir.path),
            Err(e) => {
                let path = root.join(&dir.path);
                log::warn!("⚠️  Failed to delete {}: {e}", path.display());
            }
        }
    }
    Ok(deleted)
}

/// Worktrees not to look at again before a certain time, because their PR
/// wasn't merged, they had no build output, or something failed. The key includes [`Candidate::merged`], so
/// a worktree is looked at right away once the registry says the PR merged.
pub(crate) type Holds = HashMap<(PathBuf, bool), (Instant, Duration)>;

pub(crate) fn hold(holds: &mut Holds, key: (PathBuf, bool), now: Instant) {
    let delay = match holds.get(&key) {
        Some((_, last)) => (*last * 2).min(MAX_HOLD),
        None => SCAN_INTERVAL,
    };
    holds.insert(key, (now + delay, delay));
}

/// The GitHub host of a candidate's PR, from its checkout's `origin`. The same
/// `owner/repo` may exist on another host, so this doesn't guess.
async fn pr_host(config: &LabConfig, candidate: &Candidate) -> Result<String> {
    Ok(origin(config, candidate).await?.0)
}

/// Host and `owner/repo` of a candidate's `origin`. The PR may be in another
/// repo: `origin` is the fork if the PR comes from one.
pub(crate) async fn origin(config: &LabConfig, candidate: &Candidate) -> Result<(String, String)> {
    let url = if candidate.leftover {
        crate::git::origin_url_in(&bare_repo_of(candidate)?).await?
    } else {
        crate::git::origin_url_in(&candidate.checkout).await?
    };
    let hosts = HostRegistry::from_config(config);
    let (host, owner, repo) = crate::git::parse_github_remote(&url, &hosts)?;
    crate::github::record_gh_endpoint_from_remote(&url, &hosts);
    Ok((host, crate::github::repo_slug(&owner, &repo)))
}

/// The bare repo that a candidate's worktree is from, going by its place in
/// `~/.gru/work/<owner>/<repo>/`.
pub(crate) fn bare_repo_of(candidate: &Candidate) -> Result<PathBuf> {
    let workspace = Workspace::global()?;
    let inside = candidate.worktree.strip_prefix(workspace.work())?;
    let mut parts = inside.iter();
    let (Some(owner), Some(repo)) = (parts.next(), parts.next()) else {
        anyhow::bail!("Unexpected worktree {}", candidate.worktree.display());
    };
    let mut repo = repo.to_os_string();
    repo.push(".git");
    Ok(workspace.repos().join(owner).join(repo).canonicalize()?)
}

/// Where a candidate's PR is: host, owner, repo and number.
pub(crate) async fn pr_location(
    config: &LabConfig,
    candidate: &Candidate,
) -> Result<(String, String, String, u64)> {
    let (owner, repo) = candidate
        .repo
        .split_once('/')
        .with_context(|| format!("Malformed repo '{}'", candidate.repo))?;
    let host = pr_host(config, candidate).await?;
    let number = candidate
        .pr
        .parse()
        .with_context(|| format!("Malformed PR number '{}'", candidate.pr))?;
    Ok((host, owner.to_string(), repo.to_string(), number))
}

async fn is_merged(config: &LabConfig, candidate: &Candidate) -> Result<bool> {
    if candidate.merged {
        return Ok(true);
    }
    let (host, owner, repo, number) = pr_location(config, candidate).await?;
    crate::github::is_pr_merged_via_cli(&owner, &repo, &host, number).await
}

pub(crate) async fn load_candidates() -> Result<Vec<Candidate>> {
    let entries = with_registry(|registry| Ok(registry.list())).await?;
    // Looks at every worktree, so not while holding the registry's lock.
    let work_dir = Workspace::global()?.work().to_path_buf();
    Ok(tokio::task::spawn_blocking(move || candidates(&entries, &work_dir)).await?)
}

/// Checks one candidate; `merged` is the answer if GitHub was already asked.
/// Returns whether it is done with, rather than to be looked at again later.
async fn process(config: &LabConfig, candidate: &Candidate, merged: Option<bool>) -> Result<bool> {
    let merged = match merged {
        Some(merged) => merged,
        None => is_merged(config, candidate).await?,
    };
    if !merged {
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

/// `answers` says for some PRs whether they have merged.
async fn scan(config: &LabConfig, holds: &mut Holds, answers: &HashMap<PrKey, bool>) -> Result<()> {
    scan_where(config, holds, answers, false).await
}

/// With `only_known`, looks only at PRs known to have merged, so that it needs no
/// network.
async fn scan_where(
    config: &LabConfig,
    holds: &mut Holds,
    answers: &HashMap<PrKey, bool>,
    only_known: bool,
) -> Result<()> {
    if !config.daemon.clean_build_output {
        return Ok(());
    }
    let mut found = load_candidates().await?;
    found.retain(|c| !c.leftover);
    for candidate in &mut found {
        candidate.merged |= answers.get(&candidate.key()) == Some(&true);
    }
    // Those that need no call to GitHub first.
    found.sort_by_key(|c| !c.merged);
    holds.retain(|(checkout, _), _| found.iter().any(|c| c.checkout == *checkout));

    for candidate in found.iter().filter(|c| c.merged || !only_known) {
        let key = (candidate.checkout.clone(), candidate.merged);
        if holds.get(&key).is_some_and(|(at, _)| Instant::now() < *at) {
            continue;
        }
        let checkout = candidate.checkout.clone();
        let output = tokio::task::spawn_blocking(move || {
            Ok(!find_build_output(&checkout.canonicalize()?)?.is_empty())
        })
        .await?;
        let done = match output {
            // Held too: looking through large ignored directories takes a while.
            Ok(false) => Ok(false),
            Ok(true) => {
                let merged = answers.get(&candidate.key()).copied();
                let merged = merged.filter(|_| !candidate.merged);
                process(config, candidate, merged).await
            }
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

async fn prune_archive(days: u64) -> Result<()> {
    let archive = Workspace::global()?.archive().to_path_buf();
    let now = std::time::SystemTime::now();
    let prune = move || worktree_cleanup::prune_archive(&archive, days, now);
    match tokio::task::spawn_blocking(prune).await?? {
        0 => {}
        n => tprintln!("🧹 Deleted {n} archived Minion log(s) older than {days} days"),
    }
    Ok(())
}

/// What the scans remember.
struct Memory {
    worktrees: worktree_cleanup::State,
    build_output: Holds,
}

/// Longest time the Lab waits at its end for a worktree that is being removed.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs the cleanup of merged Minions in the background of `gru lab`: their
/// worktrees, or at least the build output, and old archived logs.
pub(crate) struct Cleaner {
    config: LabConfig,
    memory: Arc<Mutex<Memory>>,
    removing: worktree_cleanup::Removing,
    last_scan: Option<Instant>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Cleaner {
    pub(crate) fn new(config: &LabConfig) -> Self {
        let removing = worktree_cleanup::Removing::default();
        let memory = Memory {
            worktrees: worktree_cleanup::State::new(removing.clone()),
            build_output: Holds::new(),
        };
        Self {
            config: config.clone(),
            memory: Arc::new(Mutex::new(memory)),
            removing,
            last_scan: None,
            task: None,
        }
    }

    /// Starts a scan if it is time for one and the last one has finished.
    pub(crate) fn tick(&mut self) {
        let waiting = self.last_scan.is_some_and(|t| t.elapsed() < SCAN_INTERVAL);
        let busy = self.task.as_ref().is_some_and(|t| !t.is_finished());
        if waiting || busy {
            return;
        }
        self.last_scan = Some(Instant::now());
        let (config, memory) = (self.config.clone(), self.memory.clone());
        self.task = Some(tokio::spawn(async move {
            let memory = &mut *memory.lock().await;
            // First what needs no network, so that an outage doesn't delay it.
            let known = memory.worktrees.known_merges();
            if let Err(e) = scan_where(&config, &mut memory.build_output, &known, true).await {
                log::warn!("⚠️  Failed to look for build output to delete: {e:#}");
            }
            let answers = worktree_cleanup::scan(&config, &mut memory.worktrees).await;
            let answers = answers.unwrap_or_else(|e| {
                log::warn!("⚠️  Failed to look for worktrees to remove: {e:#}");
                HashMap::new()
            });
            if let Err(e) = scan(&config, &mut memory.build_output, &answers).await {
                log::warn!("⚠️  Failed to look for build output to delete: {e:#}");
            }
            if let Err(e) = prune_archive(config.daemon.logs.archived_log_retention_days).await {
                log::warn!("⚠️  Failed to clean up archived Minion logs: {e:#}");
            }
        }));
    }

    /// Ends the scan, but lets a removal that has begun finish: cut off halfway,
    /// it would leave the branch and the registry entry behind.
    pub(crate) async fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
        let removal = tokio::time::timeout(STOP_TIMEOUT, self.removing.lock()).await;
        if removal.is_err() {
            log::warn!("⚠️  Still removing a worktree; the next `gru lab` removes what is left");
        }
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
        let origin = "https://github.com/o/r.git";
        run_git(dir, &["remote", "add", "origin", origin]);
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
            let found = find_build_output(&dir).unwrap();
            found.iter().map(|d| dir.join(&d.path)).collect::<Vec<_>>()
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

        // Below an ignored directory, but not in another repository there.
        mark(&dir.join("out/a/rust"));
        mark(&dir.join("out/other/target"));
        fs::create_dir(dir.join("out/other/.git")).unwrap();
        std::os::unix::fs::symlink(dir.join("target"), dir.join("out/link")).unwrap();
        assert_eq!(find(), [&[dir.join("out/a/rust")], &all[..]].concat());
        run_git(&dir, &["add", "-f", "out/a/rust/debug/deps/lib.o"]);
        assert_eq!(find(), all, "tracked");
        run_git(
            &dir,
            &["rm", "-q", "--cached", "out/a/rust/debug/deps/lib.o"],
        );
        fs::remove_dir_all(dir.join("out/a")).unwrap();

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
        assert!(find_build_output(&inner.canonicalize().unwrap()).is_err());
    }

    #[test]
    fn test_delete_does_not_follow_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let (target, other) = (tmp.path().join("target"), tmp.path().join("other"));
        mark(&target);
        mark(&other);
        std::os::unix::fs::symlink(&other, target.join("link")).unwrap();
        let open = |path: &str| BuildDir::open(tmp.path(), Path::new(path));
        open("target").unwrap().delete().unwrap();
        assert!(!target.exists());
        assert!(other.join("debug/deps/lib.o").exists());

        // Replaced after it was found, itself or its parent.
        for path in ["sub", "sub/target"] {
            mark(&tmp.path().join("sub/target"));
            let found = open("sub/target").unwrap();
            assert!(found.is_marked() && found.is_in_place(tmp.path()));
            fs::rename(tmp.path().join(path), tmp.path().join("moved")).unwrap();
            fs::create_dir_all(tmp.path().join("elsewhere")).unwrap();
            mark(&tmp.path().join("elsewhere/target"));
            let link = if path == "sub" {
                "elsewhere"
            } else {
                "elsewhere/target"
            };
            std::os::unix::fs::symlink(tmp.path().join(link), tmp.path().join(path)).unwrap();
            assert!(!found.is_in_place(tmp.path()) && open("sub/target").is_err());
            let _ = found.delete();
            let kept = tmp.path().join("elsewhere/target/debug/deps/lib.o");
            assert!(kept.exists(), "{path}");
            fs::remove_file(tmp.path().join(path)).unwrap();
            fs::remove_dir_all(tmp.path().join("moved")).unwrap();
        }
    }

    #[tokio::test]
    async fn test_cleaner_scans_when_due() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let config = LabConfig::default();

        // A scan that isn't due yet, then one that is.
        let mut cleaner = Cleaner::new(&config);
        cleaner.last_scan = Some(Instant::now());
        cleaner.tick();
        assert!(cleaner.task.is_none());
        cleaner.last_scan = None;
        cleaner.tick();
        // Aborted before it runs: this test's runtime has a single thread.
        assert!(cleaner.task.is_some() && cleaner.last_scan.is_some());
    }

    #[tokio::test]
    async fn test_stop_waits_for_a_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let mut cleaner = Cleaner::new(&LabConfig::default());
        let removal = cleaner.removing.clone().lock_owned().await;
        let stop = tokio::time::timeout(Duration::from_millis(100), cleaner.stop());
        assert!(stop.await.is_err());
        drop(removal);
        cleaner.stop().await;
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
        // Would make git read another repository's configuration.
        let env = [("GIT_COMMON_DIR", "/nonexistent")];
        if crate::github::fake_gh::run_in_child(test, &env).is_some() {
            return;
        }
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        std::env::set_var("PATH", format!("{}:/usr/bin:/bin", home.display()));
        fs::write(
            home.join("gh"),
            "#!/bin/sh\necho \"$GH_HOST $*\" >> \"$HOME/gh.calls\"\ncat \"$HOME/state\"\n",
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

        let mut off = config.clone();
        off.daemon.clean_build_output = false;
        fs::write(home.join("state"), "MERGED").unwrap();
        scan(&off, &mut Holds::new(), &HashMap::new())
            .await
            .unwrap();
        assert!(repo.join("target").exists(), "turned off");
        assert_eq!(calls(), 0);

        // Known PRs only, of which this isn't one: the answer is for another.
        let key = (repo.clone(), "o/r".to_string(), "6".to_string());
        let answers = HashMap::from([(key, true)]);
        scan_where(&config, &mut Holds::new(), &answers, true)
            .await
            .unwrap();
        assert!(repo.join("target").exists(), "another PR");
        assert_eq!(calls(), 0);

        fs::write(home.join("state"), "OPEN").unwrap();
        let mut holds = Holds::new();
        scan(&config, &mut holds, &HashMap::new()).await.unwrap();
        assert!(repo.join("target").exists(), "not merged");
        assert_eq!(calls(), 1);
        fs::write(home.join("state"), "MERGED").unwrap();
        scan(&config, &mut holds, &HashMap::new()).await.unwrap();
        assert_eq!(calls(), 1, "asked only a moment ago");

        // Its process hasn't ended.
        let lock = crate::minion_lock::MinionLock::try_acquire("M001").unwrap();
        scan(&config, &mut Holds::new(), &HashMap::new())
            .await
            .unwrap();
        assert_eq!(calls(), 2);
        assert!(repo.join("target").exists(), "locked");
        drop(lock);

        // On another host, whatever the Lab's repos say; an unknown one is skipped.
        let mut other = LabConfig::default();
        other.daemon.repos = vec!["ghe.example.com/x/y".to_string(), "o/r".to_string()];
        let origin = |url| run_git(&repo, &["remote", "set-url", "origin", url]);
        fs::write(home.join("state"), "OPEN").unwrap();
        origin("https://ghe.example.com/o/r.git");
        scan(&other, &mut Holds::new(), &HashMap::new())
            .await
            .unwrap();
        let log = fs::read_to_string(home.join("gh.calls")).unwrap();
        let last = log.lines().last().unwrap();
        assert!(last.starts_with("ghe.example.com pr view 7"), "{log}");
        fs::write(home.join("state"), "MERGED").unwrap();
        let before = calls();
        origin("https://unknown.example.com/o/r.git");
        scan(&other, &mut Holds::new(), &HashMap::new())
            .await
            .unwrap();
        assert_eq!(calls(), before);
        assert!(repo.join("target").exists(), "unknown host");
        origin("https://github.com/o/r.git");

        // A `gru prompt` that is starting in the checkout is waited for.
        let state_dir = home.join(".gru/state");
        let startup = CleanBarrier::enter_startup_in_dir(&state_dir).unwrap();
        let task = {
            let config = config.clone();
            tokio::spawn(async move { scan(&config, &mut Holds::new(), &HashMap::new()).await })
        };
        while calls() == before {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(repo.join("target").exists() && !task.is_finished());
        let mut prompt = test_support::minion_info();
        prompt.command = "prompt".to_string();
        prompt.managed_checkout = Some(false);
        prompt.worktree = repo.clone();
        prompt.pid = Some(std::process::id());
        prompt.pid_start_time = crate::minion_registry::get_process_start_time(std::process::id());
        with_registry(move |reg| reg.register("M002".to_string(), prompt))
            .await
            .unwrap();
        drop(startup);
        task.await.unwrap().unwrap();
        assert!(repo.join("target").exists(), "in use");
        with_registry(|reg| reg.remove("M002")).await.unwrap();

        scan(&config, &mut Holds::new(), &HashMap::new())
            .await
            .unwrap();
        assert!(!repo.join("target").exists());
        assert!(!repo.join("sub/target").exists());
        for kept in ["src/main.rs", "draft.rs", ".env", ".gitignore", ".git/HEAD"] {
            assert!(repo.join(kept).exists(), "{kept}");
        }
        assert!(worktree.join("events.jsonl").exists());

        let before = calls();
        scan(&config, &mut Holds::new(), &HashMap::new())
            .await
            .unwrap();
        assert_eq!(calls(), before, "nothing left to clean up");

        // The registry knows that it merged.
        mark(&repo.join("target"));
        with_registry(|reg| reg.mark_pr_merged("o/r", "7"))
            .await
            .unwrap();
        scan_where(&config, &mut holds, &HashMap::new(), true)
            .await
            .unwrap();
        assert!(!repo.join("target").exists());
        assert_eq!(calls(), before, "needs no network");

        // One that can't be deleted doesn't keep the others. (Root could.)
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        mark(&repo.join("sub/target"));
        mark(&repo.join("target"));
        let stuck = repo.join("sub/target/debug");
        let mode = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
        fs::set_permissions(&stuck, mode(0o500)).unwrap();
        scan(&config, &mut Holds::new(), &HashMap::new())
            .await
            .unwrap();
        fs::set_permissions(&stuck, mode(0o700)).unwrap();
        assert!(!repo.join("target").exists());
        assert!(
            repo.join("sub/target").join(TAG_FILE).exists(),
            "can be retried"
        );
        scan(&config, &mut Holds::new(), &HashMap::new())
            .await
            .unwrap();
        assert!(!repo.join("sub/target").exists());
    }
}
