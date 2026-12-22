//! Removes the worktrees of Minions whose PR has merged, with their local branch
//! and registry entry, once a grace period after the merge is over. The Minion's
//! event log moves to `~/.gru/archive/`, where it is deleted after a while.
//!
//! `gru lab` runs this in the background, together with [`crate::build_output`].
//! The checks that decide whether a worktree may go are those of `gru clean`.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use tokio::sync::Mutex;

use crate::build_output::{self, Candidate, Holds};
use crate::commands::clean;
use crate::commands::lab::tprintln;
use crate::config::LabConfig;
use crate::minion_registry::MinionRegistry;
use crate::workspace::Workspace;
use crate::worktree_scanner::{self, Worktree};

const EVENTS_FILE: &str = "events.jsonl";

/// Held while a worktree is being removed, so the Lab can wait for that before
/// it exits.
pub(crate) type Removing = Arc<Mutex<()>>;

/// What the scans remember about worktrees, by checkout.
#[derive(Default)]
pub(crate) struct State {
    /// When their PRs merged.
    merged_at: HashMap<PathBuf, DateTime<Utc>>,
    holds: Holds,
    /// Why they were kept, as last logged.
    kept: HashMap<PathBuf, String>,
    removing: Removing,
}

impl State {
    pub(crate) fn new(removing: Removing) -> Self {
        Self {
            removing,
            ..Self::default()
        }
    }

    fn note_kept(&mut self, candidate: &Candidate, reason: String) {
        if self.kept.get(&candidate.checkout) != Some(&reason) {
            tprintln!(
                "📌 Can't fully clean up the worktree of {} (PR #{} in {}): {reason}",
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

async fn merge_time(config: &LabConfig, candidate: &Candidate) -> Result<Option<DateTime<Utc>>> {
    let (host, owner, repo, number) = build_output::pr_location(config, candidate).await?;
    crate::github::pr_merged_at(&owner, &repo, &host, number).await
}

/// Removes the worktrees that are due. Returns, for each checkout it knows
/// about, whether the PR has merged.
pub(crate) async fn scan(config: &LabConfig, state: &mut State) -> Result<HashMap<PathBuf, bool>> {
    let mut answers = HashMap::new();
    if !config.daemon.clean_worktrees {
        return Ok(answers);
    }
    let found = build_output::load_candidates().await?;
    let known = |path: &Path| found.iter().any(|c| c.checkout == path);
    state.merged_at.retain(|path, _| known(path));
    state.holds.retain(|(path, _), _| known(path));
    state.kept.retain(|path, _| path.exists());
    // Bare repos whose remote-tracking branches are current.
    let mut fetched = HashSet::new();

    for candidate in &found {
        let checkout = &candidate.checkout;
        let held = |state: &State, merged: bool| {
            let hold = state.holds.get(&(checkout.clone(), merged));
            hold.is_some_and(|(at, _)| Instant::now() < *at)
        };
        let merged_at = match state.merged_at.get(checkout) {
            Some(at) => *at,
            None => {
                let key = (checkout.clone(), candidate.merged);
                if held(state, candidate.merged) {
                    continue;
                }
                match merge_time(config, candidate).await {
                    Ok(Some(at)) => {
                        state.holds.remove(&key);
                        state.merged_at.insert(checkout.clone(), at);
                        at
                    }
                    Ok(None) => {
                        answers.insert(checkout.clone(), false);
                        build_output::hold(&mut state.holds, key, Instant::now());
                        continue;
                    }
                    Err(e) => {
                        let reason = format!("can't tell whether the PR has merged: {e:#}");
                        state.note_kept(candidate, reason);
                        build_output::hold(&mut state.holds, key, Instant::now());
                        continue;
                    }
                }
            }
        };
        answers.insert(checkout.clone(), true);
        if held(state, true) || !is_due(config, merged_at, Utc::now()) {
            continue;
        }
        let kept = match remove(config, candidate, &mut fetched, &state.removing).await {
            Ok(None) => {
                tprintln!(
                    "🧹 Removed the worktree of {}: PR #{} in {} has merged",
                    candidate.minion_id,
                    candidate.pr,
                    candidate.repo
                );
                continue;
            }
            Ok(Some(reason)) => reason,
            Err(e) => format!("{e:#}"),
        };
        state.note_kept(candidate, kept);
        let key = (checkout.clone(), true);
        build_output::hold(&mut state.holds, key, Instant::now());
    }
    Ok(answers)
}

/// Removes the worktree of a merged candidate. Returns why it was kept, or
/// `None` if it is gone.
async fn remove(
    config: &LabConfig,
    candidate: &Candidate,
    fetched: &mut HashSet<PathBuf>,
    removing: &Removing,
) -> Result<Option<String>> {
    let (host, ..) = build_output::pr_location(config, candidate).await?;
    let repos = Workspace::global()?.repos().canonicalize()?;
    let Some(mut worktree) =
        worktree_scanner::worktree_at(&candidate.checkout, &candidate.repo, &host).await?
    else {
        return Ok(Some("it has no branch checked out".to_string()));
    };
    let bare_repo = worktree.bare_repo_path.clone();
    if !bare_repo.starts_with(repos) {
        return Ok(Some(format!(
            "its repository {} isn't one of Gru's",
            bare_repo.display()
        )));
    }
    // The commits of this PR count as merged, not those of others that used the
    // same branch name.
    worktree.pr_number = Some(candidate.pr.clone());
    // A remote-tracking branch vouches for commits, so it has to be one that
    // still exists on the remote.
    if !fetched.contains(&bare_repo) {
        crate::git::fetch_and_prune(&bare_repo).await?;
        fetched.insert(bare_repo);
    }

    // A thread of its own: the removal holds locks that can't move between
    // threads, and has to go on if the scan is aborted.
    let guard = removing.clone().lock_owned().await;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let candidate = candidate.clone();
    std::thread::spawn(move || {
        let _guard = guard;
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("Failed to start a runtime for the cleanup")
            .and_then(|runtime| runtime.block_on(remove_now(&candidate, &worktree)));
        let _ = tx.send(result);
    });
    rx.await.context("The cleanup thread panicked")?
}

async fn remove_now(candidate: &Candidate, worktree: &Worktree) -> Result<Option<String>> {
    let workspace = Workspace::global()?;
    let minion_dir = clean::minion_dir_of(worktree).unwrap_or(&worktree.path);
    let id = clean::worktree_minion_id(worktree).unwrap_or_else(|| candidate.minion_id.clone());
    let before_removal = || {
        // Things may have changed since the scan.
        let entries = MinionRegistry::load(None)?.list();
        if !candidate.is_in(&build_output::candidates(&entries, workspace.work())) {
            anyhow::bail!("another Minion uses it");
        }
        archive_events(&workspace, &id, minion_dir)
            .with_context(|| format!("Failed to archive {EVENTS_FILE}"))
    };
    let result = clean::remove_merged_worktree(&workspace, worktree, &before_removal).await;
    if minion_dir.join(EVENTS_FILE).exists() {
        discard_archived(&workspace.archive_dir(&id)?);
    }
    result
}

/// Puts the event log in `minion_dir` into the archive too. The original goes
/// with the directory, so a removal that fails loses nothing.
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
        log.set_modified(old).unwrap();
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
                 *mergedAt*) cat \"$HOME/merged_at\" ;;\n\
                 *headRefOid*) cat \"$HOME/head\" ;;\n\
                 *) echo OPEN ;;\nesac\n"
                    .to_string(),
            );
            // Fetches come from the local repository.
            script(
                "git",
                format!(
                    "#!/bin/sh\ncase \"$*\" in\n*fetch*) exec /usr/bin/git \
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

        fn merged(&self, mins_ago: i64) {
            let at = Utc::now() - chrono::Duration::minutes(mins_ago);
            self.set("merged_at", &at.to_rfc3339());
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
            let checkout = dir.join("checkout");
            let path = checkout.to_str().unwrap();
            let add = ["worktree", "add", "-q", "-b", &branch, path, "origin/main"];
            git(&self.bare, &add);
            self.set("head", &commit(&checkout, "work.rs"));
            fs::write(dir.join(EVENTS_FILE), id).unwrap();
            let mut info = test_support::minion_info();
            info.repo = "o/r".to_string();
            info.branch = branch;
            info.worktree = dir.clone();
            info.pr = Some("7".to_string());
            info.mode = MinionMode::Stopped;
            info.set_phase(OrchestrationPhase::Completed);
            let id = id.to_string();
            with_registry(move |reg| reg.register(id, info))
                .await
                .unwrap();
            dir
        }

        async fn scan(&self) -> State {
            let mut state = State::default();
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

        f.set("merged_at", "none");
        let mut state = State::default();
        let answers = scan(&f.config, &mut state).await.unwrap();
        assert!(!answers[&dir.join("checkout")]);
        scan(&f.config, &mut state).await.unwrap();
        assert!(there());
        assert_eq!(f.calls(), 1, "asked only a moment ago");

        // Merged, but in the grace period, which is over at some point.
        f.merged(5);
        let mut state = State::default();
        let answers = scan(&f.config, &mut state).await.unwrap();
        assert!(answers[&dir.join("checkout")]);
        assert!(there() && state.kept.is_empty());
        for at in state.merged_at.values_mut() {
            *at -= chrono::Duration::hours(1);
        }
        scan(&f.config, &mut state).await.unwrap();
        assert!(!dir.exists() && !f.has_branch("M001"));
        assert!(!f.registered("M001").await);
        let archived = |id: &str| {
            let path = f.home.join(".gru/archive").join(id).join(EVENTS_FILE);
            fs::read_to_string(path).unwrap_or_default()
        };
        assert_eq!(archived("M001"), "M001");

        // Without the grace period if space is short.
        let dir = f.minion("M002").await;
        f.merged(0);
        f.config.daemon.min_free_disk_gb = u64::MAX;
        f.scan().await;
        assert!(!dir.exists() && !f.has_branch("M002"));
        assert_eq!(archived("M002"), "M002");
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
        drop(lock);

        // One that asks only once the scan has started.
        let candidate = build_output::load_candidates().await.unwrap().remove(0);
        update(|info| info.set_phase(OrchestrationPhase::Waiting))
            .await
            .unwrap();
        let mut fetched = HashSet::new();
        let reason = remove(&f.config, &candidate, &mut fetched, &Removing::default())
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
        let mut state = State::default();
        scan(&f.config, &mut state).await.unwrap();
        let calls = f.calls();
        let before = state.kept.clone();
        scan(&f.config, &mut state).await.unwrap();
        assert_eq!((f.calls(), &state.kept), (calls, &before));
        git(&checkout, &["checkout", "-q", "work.rs"]);

        fs::write(dir.join("notes.txt"), "mine").unwrap();
        assert!(kept().await.contains("notes.txt"));
        fs::remove_file(dir.join("notes.txt")).unwrap();

        // A commit after the merged one. It was pushed, but the branch is gone
        // from the remote, so the tracking branch here is no proof.
        let newer = commit(&checkout, "newer.rs");
        let tracking = "refs/remotes/origin/minion/issue-1-M001";
        git(&f.bare, &["update-ref", tracking, &newer]);
        assert!(kept().await.contains("has commits not on any other branch"));
        let refs = git(&f.bare, &["for-each-ref", tracking]);
        assert_eq!(refs, "", "fetched");
        // The remote can't be reached.
        let away = f.home.join("away");
        fs::rename(&f.source, &away).unwrap();
        assert!(kept().await.contains("git fetch failed"));
        fs::rename(&away, &f.source).unwrap();
        git(&checkout, &["reset", "-q", "--hard", &head]);

        git(&checkout, &["checkout", "-q", "--detach"]);
        assert_eq!(kept().await, "it has no branch checked out");
        git(&checkout, &["checkout", "-q", "minion/issue-1-M001"]);

        // The log can't be archived.
        fs::write(f.home.join(".gru/archive/M001"), "in the way").unwrap();
        assert!(kept().await.contains("Failed to archive events.jsonl"));
        fs::remove_file(f.home.join(".gru/archive/M001")).unwrap();

        assert!(f.scan().await.kept.is_empty());
        assert!(!dir.exists() && !f.has_branch("M001") && !f.registered("M001").await);
    }
}
