//! Removes the worktrees of Minions whose PR has merged, with their local branch
//! and registry entry, once a grace period after the merge is over. The Minion's
//! event log moves to `~/.gru/archive/`, where it is deleted after a while.
//!
//! `gru lab` runs this in the background, together with [`crate::build_output`].
//! The checks that decide whether a worktree may go are those of `gru clean`.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use tokio::sync::Mutex;

use crate::build_output::{self, Candidate, Holds, PrKey};
use crate::commands::clean;
use crate::commands::lab::tprintln;
use crate::config::LabConfig;
use crate::github::Merge;
use crate::minion_registry::MinionRegistry;
use crate::workspace::Workspace;
use crate::worktree_scanner::{self, Worktree};

const EVENTS_FILE: &str = "events.jsonl";

/// Why a worktree is kept whose registry entry says so.
const LABELS_LEFT: &str = "gru:blocked or gru:waiting still has to be removed";

/// Held while a worktree is being removed, so the Lab can wait for that before
/// it exits.
pub(crate) type Removing = Arc<Mutex<()>>;

/// Longest time to wait for the commits of one PR.
const FETCH_TIMEOUT: Duration = Duration::from_secs(120);

/// What the scans remember about worktrees, by checkout.
pub(crate) struct State {
    /// The merges of their PRs, with repo and number of the PR.
    merges: HashMap<PathBuf, (String, String, Merge)>,
    holds: Holds,
    /// Why they were kept, as last logged.
    kept: HashMap<PathBuf, String>,
    removing: Removing,
    fetch_timeout: Duration,
}

impl State {
    pub(crate) fn new(removing: Removing) -> Self {
        Self {
            merges: HashMap::new(),
            holds: Holds::new(),
            kept: HashMap::new(),
            removing,
            fetch_timeout: FETCH_TIMEOUT,
        }
    }

    /// The merge of a candidate's PR, if known. The Minion may have another PR
    /// by now.
    fn merge(&self, candidate: &Candidate) -> Option<Merge> {
        let (repo, pr, merge) = self.merges.get(&candidate.checkout)?;
        ((repo, pr) == (&candidate.repo, &candidate.pr)).then(|| merge.clone())
    }

    /// PRs that have merged, for [`crate::build_output`].
    pub(crate) fn known_merges(&self) -> HashMap<PrKey, bool> {
        let key = |(checkout, (repo, pr, _)): (&PathBuf, &(String, String, Merge))| {
            ((checkout.clone(), repo.clone(), pr.clone()), true)
        };
        self.merges.iter().map(key).collect()
    }

    fn is_held(&self, checkout: &Path, merged: bool) -> bool {
        let hold = self.holds.get(&(checkout.to_path_buf(), merged));
        hold.is_some_and(|(at, _)| Instant::now() < *at)
    }

    /// Logs `what` about a candidate, unless it was the last thing logged.
    fn note_kept(&mut self, candidate: &Candidate, what: &str, reason: String) {
        if self.kept.get(&candidate.checkout) != Some(&reason) {
            tprintln!(
                "📌 {what} {} (PR #{} in {}): {reason}",
                candidate.minion_id,
                candidate.pr,
                candidate.repo
            );
            self.kept.insert(candidate.checkout.clone(), reason);
        }
    }
}

/// Whether the grace period after a merge is over. It ends at once when disk
/// space is short, but not when the space can't be measured.
fn is_due(config: &LabConfig, merged_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    let daemon = &config.daemon;
    let elapsed = u64::try_from((now - merged_at).num_minutes());
    elapsed.is_ok_and(|mins| mins >= daemon.clean_worktrees_grace_mins)
        || matches!(
            crate::disk_space::shortage(daemon.min_free_disk_gb),
            Ok(Some(_))
        )
}

async fn ask_merge(config: &LabConfig, candidate: &Candidate) -> Result<Option<Merge>> {
    let (host, owner, repo, number) = build_output::pr_location(config, candidate).await?;
    crate::github::pr_merge(&owner, &repo, &host, number).await
}

/// Removes the worktrees that are due. Returns for the PRs it knows about whether
/// they have merged.
pub(crate) async fn scan(config: &LabConfig, state: &mut State) -> Result<HashMap<PrKey, bool>> {
    let mut answers = HashMap::new();
    if !config.daemon.clean_worktrees {
        return Ok(answers);
    }
    let found = build_output::load_candidates().await?;
    let known = |path: &Path| found.iter().any(|c| c.checkout == path);
    state.merges.retain(|path, _| known(path));
    state.holds.retain(|(path, _), _| known(path));
    state.kept.retain(|path, _| path.exists() || known(path));
    // Repos whose remote didn't answer in time. Their other worktrees have to
    // wait for the next scan, so they don't hold up everything else.
    let mut hanging = HashSet::new();

    for candidate in &found {
        let checkout = &candidate.checkout;
        let merge = match state.merge(candidate) {
            Some(merge) => merge,
            None => {
                if state.is_held(checkout, candidate.merged) {
                    continue;
                }
                let key = (checkout.clone(), candidate.merged);
                match ask_merge(config, candidate).await {
                    Ok(Some(merge)) => {
                        state.holds.remove(&key);
                        let known = (candidate.repo.clone(), candidate.pr.clone(), merge.clone());
                        state.merges.insert(checkout.clone(), known);
                        merge
                    }
                    Ok(None) => {
                        answers.insert(candidate.key(), false);
                        build_output::hold(&mut state.holds, key, Instant::now());
                        continue;
                    }
                    Err(e) => {
                        let what = "Can't check the merge of";
                        state.note_kept(candidate, what, format!("{e:#}"));
                        build_output::hold(&mut state.holds, key, Instant::now());
                        continue;
                    }
                }
            }
        };
        answers.insert(candidate.key(), true);
        if state.is_held(checkout, true) || !is_due(config, merge.at, Utc::now()) {
            continue;
        }
        if hanging.contains(&candidate.repo) {
            continue;
        }
        let kept = match remove(config, candidate, &merge.branch, state).await {
            Ok(None) => continue,
            Ok(Some(reason)) => reason,
            Err(e) => {
                if e.downcast_ref::<tokio::time::error::Elapsed>().is_some() {
                    hanging.insert(&candidate.repo);
                }
                format!("{e:#}")
            }
        };
        state.note_kept(candidate, "Can't fully clean up the worktree of", kept);
        let key = (checkout.clone(), true);
        build_output::hold(&mut state.holds, key, Instant::now());
    }
    Ok(answers)
}

/// Removes the worktree of a candidate whose PR was merged from `branch`.
/// Returns why it was kept, or `None` if it is gone.
async fn remove(
    config: &LabConfig,
    candidate: &Candidate,
    branch: &str,
    state: &State,
) -> Result<Option<String>> {
    if candidate.labels_left {
        return Ok(Some(LABELS_LEFT.to_string()));
    }
    let (host, owner, repo, number) = build_output::pr_location(config, candidate).await?;
    let repos = Workspace::global()?.repos().canonicalize()?;
    let found = if candidate.leftover {
        Some(Worktree {
            path: candidate.checkout.clone(),
            branch: candidate.branch.clone(),
            repo: candidate.repo.clone(),
            host: host.clone(),
            bare_repo_path: build_output::bare_repo_of(candidate)?,
            pr_number: None,
            registry_issue: None,
        })
    } else {
        worktree_scanner::worktree_at(&candidate.checkout, &candidate.repo, &host).await?
    };
    let mut worktree = match found {
        Some(worktree) if worktree.branch == branch => worktree,
        Some(worktree) => {
            return Ok(Some(format!(
                "its branch is {}, not {branch}",
                worktree.branch
            )))
        }
        None => return Ok(Some("it has no branch checked out".to_string())),
    };
    if !worktree.bare_repo_path.starts_with(repos) {
        return Ok(Some(format!(
            "its repository {} isn't one of Gru's",
            worktree.bare_repo_path.display()
        )));
    }
    // The commits of this PR count as merged, not those of others that used the
    // same branch name.
    worktree.pr_number = Some(candidate.pr.clone());
    // The PR may have commits made on GitHub on top of the Minion's.
    let (_, origin) = build_output::origin(config, candidate).await?;
    let remote = if origin.eq_ignore_ascii_case(&candidate.repo) {
        "origin".to_string()
    } else {
        crate::git::repo_url(&host, &owner, &repo)
    };
    let timeout = state.fetch_timeout;
    crate::git::fetch_pr_head(&worktree.bare_repo_path, &remote, number, timeout).await?;

    // A thread of its own: the removal holds locks that can't move between
    // threads, and has to go on if the scan is aborted.
    let guard = state.removing.clone().lock_owned().await;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let candidate = candidate.clone();
    std::thread::spawn(move || {
        let _guard = guard;
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("Failed to start a runtime for the cleanup")
            .and_then(|runtime| runtime.block_on(remove_now(&candidate, &worktree)));
        // Here, because the scan may be gone.
        if matches!(result, Ok(None)) {
            tprintln!(
                "🧹 Removed the worktree of {}: PR #{} in {} has merged",
                candidate.minion_id,
                candidate.pr,
                candidate.repo
            );
        }
        let _ = tx.send(result);
    });
    rx.await.context("The cleanup thread panicked")?
}

/// Whether `branch` is checked out in `checkout`.
fn is_on_branch(checkout: &Path, branch: &str) -> Result<bool> {
    let args = ["symbolic-ref", "--quiet", "HEAD"].map(OsStr::new);
    let output = build_output::git(checkout, &args)?;
    let head = String::from_utf8_lossy(&output.stdout);
    Ok(head.trim() == format!("refs/heads/{branch}"))
}

async fn remove_now(candidate: &Candidate, worktree: &Worktree) -> Result<Option<String>> {
    let workspace = Workspace::global()?;
    let dir = &candidate.worktree;
    let before_removal = || {
        // Things may have changed since the scan.
        let entries = MinionRegistry::load(None)?.list();
        let now = build_output::candidates(&entries, workspace.work());
        match candidate.find_in(&now) {
            None => anyhow::bail!("another Minion uses it"),
            Some(now) if now.labels_left => anyhow::bail!(LABELS_LEFT),
            Some(_) => {}
        }
        if !candidate.leftover && !is_on_branch(&worktree.path, &worktree.branch)? {
            anyhow::bail!("another branch was checked out");
        }
        if crate::shutdown::global().is_triggered() {
            anyhow::bail!("the Lab is stopping");
        }
        archive_events(&workspace, &candidate.minion_id, dir)
            .with_context(|| format!("Failed to archive {EVENTS_FILE}"))
    };
    clean::remove_merged_worktree(&workspace, worktree, dir, &before_removal).await
}

/// Puts the event log in `minion_dir` into the archive too. The original goes
/// with the directory, so a removal that fails loses nothing. The archived one
/// then stays as well: once the Minion's lock is released, it may already be that
/// of another Lab's removal.
fn archive_events(workspace: &Workspace, id: &str, minion_dir: &Path) -> Result<()> {
    let source = minion_dir.join(EVENTS_FILE);
    match source.symlink_metadata() {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => anyhow::bail!("{} isn't a regular file", source.display()),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    let dir = workspace.archive_dir(id)?;
    std::fs::create_dir_all(&dir)?;
    let target = dir.join(EVENTS_FILE);
    // Left by a removal that was cut off.
    match std::fs::remove_file(&target) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    // A link needs no space. The archive may be on another disk, though.
    if std::fs::hard_link(&source, &target).is_err() {
        if let Err(e) = std::fs::copy(&source, &target) {
            discard_archived(&dir);
            return Err(e.into());
        }
    }
    Ok(())
}

/// Deletes the event log in an archive directory, and the directory if that was
/// all it had.
fn discard_archived(dir: &Path) {
    match std::fs::remove_file(dir.join(EVENTS_FILE)) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            log::warn!("⚠️  Failed to delete the log in {}: {e}", dir.display());
        }
        _ => {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// Deletes the event logs archived more than `days` ago; 0 keeps them all. The
/// time is that of the directory, which changed when the log was put there. The
/// log itself is as old as the Minion's last event.
pub(crate) fn prune_archive(archive: &Path, days: u64, now: SystemTime) -> Result<usize> {
    let retention = Duration::from_secs(days.saturating_mul(86_400));
    let Some(cutoff) = now.checked_sub(retention).filter(|_| days > 0) else {
        return Ok(0);
    };
    let mut pruned = 0;
    for entry in std::fs::read_dir(archive)?.flatten() {
        let dir = entry.path();
        let old = entry.metadata().is_ok_and(|meta| {
            meta.is_dir() && meta.modified().is_ok_and(|modified| modified < cutoff)
        });
        if old && dir.join(EVENTS_FILE).exists() {
            discard_archived(&dir);
            pruned += usize::from(!dir.join(EVENTS_FILE).exists());
        }
    }
    Ok(pruned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::minion_registry::{test_support, with_registry, MinionMode, OrchestrationPhase};
    use std::fs;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn commit(checkout: &Path, name: &str) -> String {
        fs::write(checkout.join(name), name).unwrap();
        git(checkout, &["add", name]);
        git(checkout, &["commit", "-q", "-m", name]);
        git(checkout, &["rev-parse", "HEAD"])
    }

    #[test]
    fn test_archive_and_prune() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::new_with_root(tmp.path().join("gru")).unwrap();
        let minion_dir = tmp.path().join("minion");
        fs::create_dir(&minion_dir).unwrap();
        archive_events(&ws, "M001", &minion_dir).unwrap();
        assert!(!ws.archive().join("M001").exists(), "no log");

        fs::write(minion_dir.join(EVENTS_FILE), "new").unwrap();
        // The Minion's last event was long ago.
        let old = SystemTime::now() - Duration::from_secs(90 * 86_400);
        let log = minion_dir.join(EVENTS_FILE);
        let log = fs::File::options().write(true).open(log).unwrap();
        crate::lab_log::set_mtime(&log, old).unwrap();
        // One left by a removal that was cut off.
        let archived = ws.archive().join("M001").join(EVENTS_FILE);
        fs::create_dir(archived.parent().unwrap()).unwrap();
        fs::write(&archived, "partial").unwrap();
        archive_events(&ws, "M001", &minion_dir).unwrap();
        assert_eq!(fs::read_to_string(&archived).unwrap(), "new");

        let prune = |days, after: u64| {
            let now = SystemTime::now() + Duration::from_secs(after * 86_400);
            prune_archive(ws.archive(), days, now).unwrap()
        };
        // Things that aren't archived logs stay.
        fs::create_dir(ws.archive().join("mine")).unwrap();
        fs::write(ws.archive().join("mine/notes"), "").unwrap();
        fs::write(ws.archive().join("file"), "").unwrap();
        assert_eq!(prune(30, 29), 0, "counts from when it was archived");
        assert_eq!(prune(0, 1000), 0, "turned off");
        assert!(archived.exists());
        assert_eq!(prune(30, 31), 1);
        assert!(!ws.archive().join("M001").exists());
        assert!(ws.archive().join("mine/notes").exists() && ws.archive().join("file").exists());

        // Not into a place outside the archive, and not if that can't be written.
        assert!(archive_events(&ws, "../M001", &minion_dir).is_err());
        fs::write(ws.archive().join("M002"), "in the way").unwrap();
        assert!(archive_events(&ws, "M002", &minion_dir).is_err());
    }

    #[test]
    fn test_is_due() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let mut config = LabConfig::default();
        config.daemon.min_free_disk_gb = 0;
        let now = Utc::now();
        let merged = |mins| now - chrono::Duration::minutes(mins);
        assert!(!is_due(&config, merged(59), now));
        assert!(is_due(&config, merged(60), now));
        assert!(!is_due(&config, merged(-5), now), "the clocks differ");
        config.daemon.min_free_disk_gb = u64::MAX;
        assert!(is_due(&config, merged(0), now), "disk space is short");
    }

    fn new_state() -> State {
        State::new(Removing::default())
    }

    /// A workspace in `$HOME/.gru` with a bare repo of `o/r`, and scripts that
    /// stand in for GitHub.
    struct Fixture {
        home: PathBuf,
        source: PathBuf,
        bare: PathBuf,
        config: LabConfig,
    }

    impl Fixture {
        fn new() -> Self {
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            std::env::set_var("PATH", format!("{}:/usr/bin:/bin", home.display()));
            let source = home.join("remote/o/r.git");
            let script = |name: &str, text: String| {
                let path = home.join(name);
                fs::write(&path, text).unwrap();
                let mode = std::os::unix::fs::PermissionsExt::from_mode(0o700);
                fs::set_permissions(&path, mode).unwrap();
            };
            script(
                "gh",
                "#!/bin/sh\necho \"$*\" >> \"$HOME/gh.calls\"\n\
                 case \"$*\" in\n\
                 *mergedAt*) cat \"$HOME/merge\" ;;\n\
                 *headRefOid*) cat \"$HOME/head\" ;;\n\
                 *) echo OPEN ;;\nesac\n"
                    .to_string(),
            );
            // Fetches come from the local repository.
            script(
                "git",
                format!(
                    "#!/bin/sh\ncase \"$*\" in\n\
                     *'worktree remove'*|*'update-ref -d'*)\n\
                     echo $(ps -o pgid= -p $$) >> \"$HOME/deletions\" ;;\n\
                     *refs/pull/*) if [ -e \"$HOME/hang\" ]; then\n\
                     echo >> \"$HOME/hang\"; exec sleep 60; fi ;;\nesac\n\
                     case \"$*\" in\n*fetch*) exec /usr/bin/git \
                     -c url.{}/.insteadOf=https://github.com/ \"$@\" ;;\nesac\n\
                     exec /usr/bin/git \"$@\"\n",
                    home.join("remote").display()
                ),
            );
            fs::create_dir_all(&source).unwrap();
            git(&source, &["init", "-q", "-b", "main"]);
            commit(&source, "base.rs");
            let bare = home.join(".gru/repos/o/r.git");
            fs::create_dir_all(&bare).unwrap();
            git(&bare, &["init", "-q", "--bare"]);
            let url = "https://github.com/o/r.git";
            git(&bare, &["remote", "add", "origin", url]);
            git(&bare, &["fetch", "-q", "origin"]);
            let mut config = LabConfig::default();
            config.daemon.min_free_disk_gb = 0;
            Self {
                home,
                source,
                bare,
                config,
            }
        }

        fn set(&self, file: &str, text: &str) {
            fs::write(self.home.join(file), text).unwrap();
        }

        fn set_merge(&self, at: &str, id: &str) {
            let branch = format!("minion/issue-1-{id}");
            let reply = format!(r#"{{"mergedAt":{at},"headRefName":"{branch}"}}"#);
            self.set("merge", &reply);
        }

        fn merged(&self, mins_ago: i64) {
            let at = Utc::now() - chrono::Duration::minutes(mins_ago);
            self.set_merge(&format!("\"{}\"", at.to_rfc3339()), "M001");
        }

        /// Makes `sha` the head of the PR.
        fn set_head(&self, sha: &str) {
            self.set("head", sha);
            let to = self.source.to_str().unwrap();
            let refspec = format!("+{sha}:refs/pull/7/head");
            git(&self.bare, &["push", "-q", to, &refspec]);
        }

        fn calls(&self) -> usize {
            let calls = fs::read_to_string(self.home.join("gh.calls"));
            calls.unwrap_or_default().lines().count()
        }

        /// A finished Minion with one commit that was squash-merged. Returns its
        /// directory.
        async fn minion(&self, id: &str) -> PathBuf {
            let branch = format!("minion/issue-1-{id}");
            let dir = self.home.join(".gru/work/o/r").join(&branch);
            self.minion_in(id, &branch, &dir, &dir.join("checkout"))
                .await;
            dir
        }

        async fn minion_in(&self, id: &str, branch: &str, dir: &Path, checkout: &Path) {
            let path = checkout.to_str().unwrap();
            let add = ["worktree", "add", "-q", "-b", branch, path, "origin/main"];
            git(&self.bare, &add);
            self.set_head(&commit(checkout, "work.rs"));
            fs::write(dir.join(EVENTS_FILE), id).unwrap();
            let mut info = test_support::minion_info();
            info.repo = "o/r".to_string();
            info.branch = branch.to_string();
            info.worktree = dir.to_path_buf();
            info.pr = Some("7".to_string());
            info.mode = MinionMode::Stopped;
            info.set_phase(OrchestrationPhase::Completed);
            let id = id.to_string();
            with_registry(move |reg| reg.register(id, info))
                .await
                .unwrap();
        }

        fn archived(&self, id: &str) -> String {
            let path = self.home.join(".gru/archive").join(id).join(EVENTS_FILE);
            fs::read_to_string(path).unwrap_or_default()
        }

        async fn scan(&self) -> State {
            let mut state = new_state();
            scan(&self.config, &mut state).await.unwrap();
            state
        }

        async fn registered(&self, id: &str) -> bool {
            let id = id.to_string();
            with_registry(move |reg| Ok(reg.get(&id).is_some()))
                .await
                .unwrap()
        }

        fn has_branch(&self, id: &str) -> bool {
            let name = format!("minion/issue-1-{id}");
            !git(&self.bare, &["branch", "--list", &name]).is_empty()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_scan_removes_merged_worktrees() {
        let test = "worktree_cleanup::tests::test_scan_removes_merged_worktrees";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let mut f = Fixture::new();
        let dir = f.minion("M001").await;
        let there = || dir.join("checkout/work.rs").exists() && dir.join(EVENTS_FILE).exists();

        f.config.daemon.clean_worktrees = false;
        f.merged(120);
        f.scan().await;
        assert!(there() && f.calls() == 0, "turned off");
        f.config.daemon.clean_worktrees = true;

        f.set_merge("null", "M001");
        let mut state = new_state();
        let answers = scan(&f.config, &mut state).await.unwrap();
        assert!(answers.values().eq([&false]));
        scan(&f.config, &mut state).await.unwrap();
        assert!(there());
        assert_eq!(f.calls(), 1, "asked only a moment ago");

        // Merged, but in the grace period, which is over at some point.
        f.merged(5);
        let mut state = new_state();
        let answers = scan(&f.config, &mut state).await.unwrap();
        assert!(answers.values().eq([&true]));
        assert!(there() && state.kept.is_empty());
        for (.., merge) in state.merges.values_mut() {
            merge.at -= chrono::Duration::hours(1);
        }
        // Not if that was the merge of an earlier PR, and this one is open.
        let set_pr = |pr: &'static str| {
            with_registry(move |reg| reg.update("M001", |info| info.pr = Some(pr.to_string())))
        };
        set_pr("8").await.unwrap();
        f.set_merge("null", "M001");
        let answers = scan(&f.config, &mut state).await.unwrap();
        assert!(there() && answers.values().eq([&false]));
        set_pr("7").await.unwrap();
        // The PR also has a commit that someone made on GitHub.
        let head = fs::read_to_string(f.home.join("head")).unwrap();
        git(&f.source, &["checkout", "-q", "--detach", &head]);
        let newer = commit(&f.source, "suggestion.rs");
        git(&f.source, &["update-ref", "refs/pull/7/head", &newer]);
        f.set("head", &newer);
        let refs = || git(&f.bare, &["for-each-ref", "refs/remotes"]);
        let before = refs();
        commit(&f.source, "later.rs");
        git(&f.source, &["branch", "-f", "main"]);
        scan(&f.config, &mut state).await.unwrap();
        assert!(!dir.exists() && !f.has_branch("M001"));
        assert!(!f.registered("M001").await);
        assert_eq!(f.archived("M001"), "M001");
        // Ctrl-C in the Lab's terminal doesn't reach what deletes.
        let groups = fs::read_to_string(f.home.join("deletions")).unwrap();
        let own = unsafe { libc::getpgrp() };
        let groups: Vec<i32> = groups.lines().map(|l| l.parse().unwrap()).collect();
        assert_eq!(groups.len(), 2, "worktree and branch");
        assert!(!groups.contains(&own), "{groups:?}, own {own}");
        assert_eq!(refs(), before, "other Minions' pushes rely on these");

        // Without the grace period if space is short.
        let dir = f.minion("M002").await;
        f.set_merge(&format!("\"{}\"", Utc::now().to_rfc3339()), "M002");
        f.config.daemon.min_free_disk_gb = u64::MAX;
        f.scan().await;
        assert!(!dir.exists() && !f.has_branch("M002"));
        assert_eq!(f.archived("M002"), "M002");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_scan_keeps_worktrees_in_use_or_with_work() {
        let test = "worktree_cleanup::tests::test_scan_keeps_worktrees_in_use_or_with_work";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let f = Fixture::new();
        f.merged(120);
        let dir = f.minion("M001").await;
        let checkout = dir.join("checkout");
        let head = fs::read_to_string(f.home.join("head")).unwrap();
        // Scans, checks that all is still there, and returns the logged reason.
        let kept = || async {
            let state = f.scan().await;
            assert!(checkout.join("work.rs").exists());
            assert_eq!(fs::read_to_string(dir.join(EVENTS_FILE)).unwrap(), "M001");
            assert!(f.has_branch("M001") && f.registered("M001").await);
            assert!(!f.home.join(".gru/archive/M001/events.jsonl").exists());
            state.kept.into_values().next().unwrap_or_default()
        };
        let update = |change: fn(&mut crate::minion_registry::MinionInfo)| {
            with_registry(move |reg| reg.update("M001", change))
        };

        // Waiting for an answer, or running.
        update(|info| info.set_phase(OrchestrationPhase::Waiting))
            .await
            .unwrap();
        assert_eq!(kept().await, "");
        update(|info| info.set_phase(OrchestrationPhase::Completed))
            .await
            .unwrap();
        let lock = crate::minion_lock::MinionLock::try_acquire("M001").unwrap();
        assert!(kept().await.contains("Could not lock minion M001"));
        // Another Lab's removal has the lock, and has just archived the log.
        let archive = f.home.join(".gru/archive/M001");
        fs::create_dir(&archive).unwrap();
        fs::write(archive.join(EVENTS_FILE), "theirs").unwrap();
        f.scan().await;
        assert_eq!(f.archived("M001"), "theirs");
        fs::remove_dir_all(&archive).unwrap();
        drop(lock);

        // The entry is still needed to remove a label.
        update(|info| info.waiting_label_left = true).await.unwrap();
        assert_eq!(kept().await, LABELS_LEFT);
        update(|info| info.waiting_label_left = false)
            .await
            .unwrap();

        // One that asks only once the scan has started.
        let candidate = build_output::load_candidates().await.unwrap().remove(0);
        update(|info| info.set_phase(OrchestrationPhase::Waiting))
            .await
            .unwrap();
        let branch = "minion/issue-1-M001";
        let reason = remove(&f.config, &candidate, branch, &new_state())
            .await
            .unwrap();
        assert!(reason.unwrap().contains("Could not lock minion M001"));
        update(|info| info.set_phase(OrchestrationPhase::Completed))
            .await
            .unwrap();
        assert!(checkout.exists());

        fs::write(checkout.join("work.rs"), "changed").unwrap();
        assert_eq!(kept().await, "uncommitted changes (1 modified)");
        // The reason is logged once, and the next try comes later.
        let mut state = new_state();
        scan(&f.config, &mut state).await.unwrap();
        let calls = f.calls();
        let before = state.kept.clone();
        scan(&f.config, &mut state).await.unwrap();
        assert_eq!((f.calls(), &state.kept), (calls, &before));
        git(&checkout, &["checkout", "-q", "work.rs"]);

        // Tracked, although `gru clean` takes it for a file that doesn't matter.
        fs::write(checkout.join("Cargo.lock"), "mine").unwrap();
        git(&checkout, &["add", "Cargo.lock"]);
        assert_eq!(kept().await, "uncommitted changes (1 modified)");
        git(&checkout, &["rm", "-q", "-f", "Cargo.lock"]);

        fs::write(dir.join("notes.txt"), "mine").unwrap();
        assert!(kept().await.contains("notes.txt"));
        fs::remove_file(dir.join("notes.txt")).unwrap();

        // A commit after the merged one. It was pushed, but the tracking branch
        // is no proof that it is still on the remote.
        let newer = commit(&checkout, "newer.rs");
        let tracking = "refs/remotes/origin/minion/issue-1-M001";
        git(&f.bare, &["update-ref", tracking, &newer]);
        assert!(kept().await.contains("has commits not in the merged PR"));
        // The remote can't be reached.
        let away = f.home.join("away");
        fs::rename(&f.source, &away).unwrap();
        assert!(kept().await.contains("git fetch failed"));
        fs::rename(&away, &f.source).unwrap();
        git(&checkout, &["reset", "-q", "--hard", &head]);

        git(&checkout, &["bisect", "start"]);
        assert_eq!(kept().await, "a bisect is in progress");
        git(&checkout, &["bisect", "reset"]);

        git(&checkout, &["checkout", "-q", "--detach"]);
        assert_eq!(kept().await, "it has no branch checked out");
        // Another branch, whose commits are all in the PR.
        git(&checkout, &["checkout", "-q", "-b", "main", "origin/main"]);
        let reason = "its branch is main, not minion/issue-1-M001";
        let state = f.scan().await;
        assert_eq!(state.kept.into_values().next().unwrap(), reason);
        assert!(checkout.exists() && f.has_branch("M001"));
        assert!(!git(&f.bare, &["branch", "--list", "main"]).is_empty());
        assert!(!is_on_branch(&checkout, branch).unwrap());
        git(&checkout, &["checkout", "-q", "minion/issue-1-M001"]);
        assert!(is_on_branch(&checkout, branch).unwrap());

        // The log can't be archived.
        fs::write(f.home.join(".gru/archive/M001"), "in the way").unwrap();
        assert!(kept().await.contains("Failed to archive events.jsonl"));
        fs::remove_file(f.home.join(".gru/archive/M001")).unwrap();

        assert!(f.scan().await.kept.is_empty());
        assert!(!dir.exists() && !f.has_branch("M001") && !f.registered("M001").await);
    }

    /// Issue #1093.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_scan_removes_worktrees_with_submodules() {
        let test = "worktree_cleanup::tests::test_scan_removes_worktrees_with_submodules";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let f = Fixture::new();
        f.merged(120);
        let library = f.home.join("remote/o/library.git");
        fs::create_dir_all(&library).unwrap();
        git(&library, &["init", "-q", "-b", "main"]);
        commit(&library, "lib.rs");
        let dir = f.minion("M001").await;
        let checkout = dir.join("checkout");
        let mut add = vec!["-c", "protocol.file.allow=always", "submodule", "add"];
        add.extend(["-q", library.to_str().unwrap(), "library"]);
        git(&checkout, &add);
        git(&checkout, &["commit", "-q", "-m", "library"]);
        f.set_head(&git(&checkout, &["rev-parse", "HEAD"]));

        let submodule = checkout.join("library");
        let kept = || async {
            let state = f.scan().await;
            assert!(submodule.join("lib.rs").exists());
            assert!(f.has_branch("M001") && f.registered("M001").await);
            state.kept.into_values().next().unwrap_or_default()
        };
        fs::write(submodule.join("new.rs"), "").unwrap();
        assert_eq!(kept().await, "uncommitted changes (1 modified)");
        fs::remove_file(submodule.join("new.rs")).unwrap();
        fs::write(submodule.join("lib.rs"), "changed").unwrap();
        assert_eq!(kept().await, "uncommitted changes (1 modified)");
        git(&submodule, &["checkout", "-q", "lib.rs"]);

        // On a branch that isn't checked out.
        git(&submodule, &["checkout", "-q", "-b", "fix"]);
        commit(&submodule, "fix.rs");
        git(&submodule, &["checkout", "-q", "main"]);
        let unpushed = "submodule library has commits that aren't on any remote branch";
        assert_eq!(kept().await, unpushed);
        git(&submodule, &["push", "-q", "origin", "fix"]);

        let state = f.scan().await;
        assert!(state.kept.is_empty(), "{:?}", state.kept);
        assert!(!dir.exists() && !f.has_branch("M001") && !f.registered("M001").await);
        assert_eq!(f.archived("M001"), "M001");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_scan_waits_for_a_hanging_remote_once() {
        let test = "worktree_cleanup::tests::test_scan_waits_for_a_hanging_remote_once";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let f = Fixture::new();
        let mut state = new_state();
        state.fetch_timeout = Duration::from_secs(1);
        for id in ["M001", "M002"] {
            let merge = Merge {
                at: Utc::now() - chrono::Duration::hours(2),
                branch: format!("minion/issue-1-{id}"),
            };
            let known = ("o/r".to_string(), "7".to_string(), merge);
            let checkout = f.minion(id).await.join("checkout");
            state.merges.insert(checkout, known);
        }
        f.set("hang", "");
        let fetches = || fs::read_to_string(f.home.join("hang")).unwrap().len();

        let answers = scan(&f.config, &mut state).await.unwrap();
        assert_eq!(fetches(), 1);
        let reasons: Vec<_> = state.kept.values().collect();
        assert!(reasons[0].starts_with("git fetch timed out"), "{reasons:?}");
        assert_eq!(state.kept.len(), 1);
        // The build output of both can be deleted right away.
        assert_eq!(answers.len(), 2);
        assert!(answers
            .iter()
            .all(|((dir, ..), merged)| *merged && dir.exists()));

        // The other one has its turn in the next scan.
        scan(&f.config, &mut state).await.unwrap();
        assert_eq!((fetches(), state.kept.len()), (2, 2));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_scan_finishes_a_removal_that_ended_early() {
        let test = "worktree_cleanup::tests::test_scan_finishes_a_removal_that_ended_early";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let f = Fixture::new();
        f.merged(120);
        // With and without git's record of the worktree.
        for forget in [true, false] {
            let dir = f.minion("M001").await;
            let checkout = dir.join("checkout");
            if forget {
                git(&f.bare, &["worktree", "remove", checkout.to_str().unwrap()]);
            } else {
                fs::remove_dir_all(&checkout).unwrap();
            }
            // Not with commits that aren't merged.
            let head = fs::read_to_string(f.home.join("head")).unwrap();
            f.set_head(&git(&f.bare, &["rev-parse", "origin/main"]));
            let mut state = f.scan().await;
            let reason = state.kept.values().next().unwrap().clone();
            assert!(reason.contains("not in the merged PR"), "{reason}");
            assert!(dir.exists() && f.has_branch("M001") && f.registered("M001").await);
            f.set_head(&head);
            state.holds.clear();
            scan(&f.config, &mut state).await.unwrap();
            assert!(!dir.exists() && !f.has_branch("M001"));
            assert!(!f.registered("M001").await);
            assert_eq!(f.archived("M001"), "M001");
        }

        // Of a checkout without its `.git`, the files may be wanted.
        let dir = f.minion("M001").await;
        fs::remove_file(dir.join("checkout/.git")).unwrap();
        f.scan().await;
        assert!(dir.join("checkout/work.rs").exists() && f.has_branch("M001"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_scan_goes_by_the_registry_not_by_names() {
        let test = "worktree_cleanup::tests::test_scan_goes_by_the_registry_not_by_names";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let f = Fixture::new();
        let set_branch = |branch: &str| {
            let at = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
            let reply = format!(r#"{{"mergedAt":"{at}","headRefName":"{branch}"}}"#);
            f.set("merge", &reply);
        };
        let work = f.home.join(".gru/work/o/r");
        // Another Minion with an ID that is also a branch's name.
        let other = f.minion("M001").await;
        with_registry(|reg| reg.update("M001", |info| info.pr = None))
            .await
            .unwrap();
        fs::create_dir(f.home.join(".gru/archive/M001")).unwrap();
        fs::write(f.home.join(".gru/archive/M001").join(EVENTS_FILE), "old").unwrap();

        // In the legacy layout, the log is in the checkout.
        for (id, branch) in [("M002", "feature/M001"), ("M003", "feature/checkout")] {
            let dir = work.join(branch);
            f.minion_in(id, branch, &dir, &dir).await;
            set_branch(branch);
            let state = f.scan().await;
            assert!(state.kept.is_empty(), "{:?}", state.kept);
            assert!(!dir.exists() && !f.registered(id).await);
            assert!(git(&f.bare, &["branch", "--list", branch]).is_empty());
            assert_eq!(f.archived(id), id);
        }
        assert!(other.join("checkout/work.rs").exists());
        assert!(f.registered("M001").await);
        assert_eq!(f.archived("M001"), "old");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_scan_removes_worktrees_of_forks() {
        let test = "worktree_cleanup::tests::test_scan_removes_worktrees_of_forks";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let f = Fixture::new();
        f.merged(120);
        let dir = f.minion("M001").await;
        // The PR is in o/r, and this has no such PR.
        let fork = f.home.join("remote/fork/r.git");
        fs::create_dir_all(&fork).unwrap();
        git(&fork, &["init", "-q", "--bare"]);
        let url = "https://github.com/fork/r.git";
        git(&f.bare, &["remote", "set-url", "origin", url]);
        let state = f.scan().await;
        assert!(state.kept.is_empty(), "{:?}", state.kept);
        assert!(!dir.exists() && !f.has_branch("M001"));
    }
}
