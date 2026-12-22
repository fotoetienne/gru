//! `gru stop` against real worker and agent processes.
#![cfg(unix)]

mod common;

use common::{Fixture, ISSUE_URL};
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const START: &str = r#"printf '%s\n' '{"type":"stream_event","event":{"type":"message_start","message":{"id":"fixture-agent","role":"assistant"}}}'"#;

/// An agent script that writes its PID to `$HOME/agent.pid` and works until it
/// is stopped, after running `setup`.
fn agent_script(setup: &str) -> String {
    format!(
        "#!/bin/sh\n{setup}\n{START}\n\
         echo $$ > \"$HOME/agent.tmp\"; mv \"$HOME/agent.tmp\" \"$HOME/agent.pid\"\n\
         while :; do sleep 1; done\n"
    )
}

fn wait_until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn read_pid(path: &Path) -> u32 {
    wait_until(&format!("{}", path.display()), || {
        fs::read_to_string(path).ok()?.trim().parse().ok()
    })
}

/// Whether `pid` is running. A zombie has ended.
fn is_running(pid: u32) -> bool {
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&output.stdout).trim().to_string();
    !stat.is_empty() && !stat.starts_with('Z')
}

fn parent_of(pid: u32) -> u32 {
    let output = Command::new("ps")
        .args(["-o", "ppid=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap()
}

/// Kills what a failed test leaves behind.
#[derive(Default)]
struct Cleanup(Vec<u32>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for pid in &self.0 {
            if is_running(*pid) {
                let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            }
        }
    }
}

struct Running {
    fixture: Fixture,
    minion_id: String,
    worker: u32,
    agent: u32,
    cleanup: Cleanup,
}

impl Running {
    /// `gru do` in the background, with its agent at work.
    fn start(agent_setup: &str) -> Self {
        let fixture = Fixture::new(&agent_script(agent_setup));
        let output = fixture
            .gru()
            .args(["do", ISSUE_URL, "--agent", "claude", "--no-watch"])
            .args(["--ignore-deps", "--detach"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        // The registry has the worker's PID, or already the agent's.
        let recorded = fixture.minion().1["pid"].as_u64();
        let mut cleanup = Cleanup(recorded.map(|pid| pid as u32).into_iter().collect());
        let agent = read_pid(&fixture.home.join("agent.pid"));
        let worker = parent_of(agent);
        cleanup.0 = vec![worker, agent];
        wait_until("the agent's PID in the registry", || {
            (fixture.minion().1["pid"] == agent).then_some(())
        });
        Self {
            minion_id: fixture.minion().0,
            fixture,
            worker,
            agent,
            cleanup,
        }
    }

    fn checkout(&self) -> PathBuf {
        Path::new(self.fixture.minion().1["worktree"].as_str().unwrap()).join("checkout")
    }

    fn stop(&self, args: &[&str]) -> Output {
        self.fixture
            .gru()
            .args(["stop", &self.minion_id])
            .args(args)
            .output()
            .unwrap()
    }

    fn assert_stopped_processes(&self, output: &Output) {
        assert!(output.status.success(), "{output:?}");
        assert!(!is_running(self.worker), "worker still running: {output:?}");
        assert!(!is_running(self.agent), "agent still running: {output:?}");
    }

    fn assert_stopped(&self, output: &Output) {
        self.assert_stopped_processes(output);
        let entry = self.fixture.minion().1;
        assert_eq!(entry["mode"], "stopped");
        assert_eq!(entry["status"], "stopped");
        assert!(entry["pid"].is_null(), "{entry}");
    }

    /// Replaces the worker by one that is resolving rebase conflicts: the
    /// registry has the worker's PID, and nothing records the agent's.
    fn switch_to_rebase(&mut self, agent_setup: &str) -> Child {
        self.assert_stopped(&self.stop(&[]));
        self.cleanup.0.clear();
        let pid_file = self.fixture.home.join("agent.pid");
        fs::remove_file(&pid_file).unwrap();
        let agent = self.fixture.root.path().join("bin/claude");
        fs::write(&agent, agent_script(agent_setup)).unwrap();

        // `sh` runs the file named `do`, and `ps` shows a `gru do` worker.
        // It runs in the Minion's directory, since its entry has no start time.
        let dir = self.checkout().parent().unwrap().to_path_buf();
        let script = format!(
            "(cd '{}' && exec '{}' --print --output-format stream-json rebase) &\nwait\n",
            self.checkout().display(),
            agent.display()
        );
        fs::write(dir.join("do"), script).unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .arg0("/fixture/gru")
            .args(["do", ISSUE_URL, "--worker", &self.minion_id])
            .current_dir(&dir)
            .env("HOME", &self.fixture.home)
            .stdout(Stdio::null());
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        self.worker = child.id();
        self.cleanup.0.push(self.worker);
        self.agent = read_pid(&pid_file);
        self.cleanup.0.push(self.agent);
        self.edit_entry(|entry, worker| {
            entry["pid"] = worker.into();
            entry["pid_start_time"] = serde_json::Value::Null;
            entry["mode"] = "autonomous".into();
            entry["status"] = "active".into();
            entry["orchestration_phase"] = "monitoring_pr".into();
        });
        child
    }

    /// Puts a script in front of everything else in the `PATH`.
    fn install(&self, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;

        // Replaced in one step, since a shell may still be reading the old one.
        let path = self.fixture.root.path().join("bin").join(name);
        let new = path.with_extension("new");
        fs::write(&new, script).unwrap();
        fs::set_permissions(&new, fs::Permissions::from_mode(0o700)).unwrap();
        fs::rename(&new, &path).unwrap();
    }

    fn lock_is_free(&self) -> bool {
        let path = self
            .fixture
            .home
            .join(format!(".gru/state/minions/{}.lock", self.minion_id));
        let file = fs::File::open(path).unwrap();
        fs2::FileExt::try_lock_shared(&file).is_ok()
    }

    fn edit_entry(&self, edit: impl FnOnce(&mut serde_json::Value, u32)) {
        let path = self.fixture.home.join(".gru/state/minions.json");
        let mut registry: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        edit(&mut registry["minions"][&self.minion_id], self.worker);
        fs::write(&path, serde_json::to_vec(&registry).unwrap()).unwrap();
    }
}

#[test]
fn stops_worker_and_agent_of_a_first_run() {
    let minion = Running::start("");
    let mut own_session = Command::new("sleep")
        .arg("60")
        .current_dir(minion.checkout())
        .spawn()
        .unwrap();

    let output = minion.stop(&[]);

    let session_running = own_session.try_wait().unwrap().is_none();
    own_session.kill().unwrap();
    own_session.wait().unwrap();
    minion.assert_stopped(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("`gru lab` for this repo resumes"),
        "{stdout}"
    );
    assert!(session_running, "an unrelated process was stopped");
}

#[test]
fn stops_worker_that_is_not_recorded() {
    let minion = Running::start("");
    minion.edit_entry(|entry, _| entry["pid"] = serde_json::Value::Null);
    minion.assert_stopped(&minion.stop(&[]));
}

#[test]
fn stops_agent_that_resolves_rebase_conflicts() {
    let mut minion = Running::start("");
    // Not waited for, like a worker of a busy Lab: a zombie counts as ended.
    let mut worker = minion.switch_to_rebase("");
    let output = minion.stop(&[]);
    minion.assert_stopped(&output);
    worker.wait().unwrap();
}

#[test]
fn stops_agent_whose_worker_is_already_gone() {
    let mut minion = Running::start("");
    let mut worker = minion.switch_to_rebase("");
    worker.kill().unwrap();
    worker.wait().unwrap();
    assert!(is_running(minion.agent));
    minion.assert_stopped(&minion.stop(&[]));
}

#[test]
fn reports_agent_that_ignores_sigterm_and_force_kills_it() {
    let mut minion = Running::start("");
    let mut worker = minion.switch_to_rebase("trap '' TERM");

    let output = minion.stop(&[]);
    worker.wait().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        stderr.contains(&format!("PID {}", minion.agent)),
        "{stderr}"
    );
    assert!(stderr.contains("--force"), "{stderr}");
    assert!(is_running(minion.agent));
    let entry = minion.fixture.minion().1;
    assert_eq!(entry["mode"], "autonomous");
    assert_eq!(entry["status"], "active");
    // Still counts as running, though the worker is gone.
    assert_eq!(entry["pid"], minion.agent);

    minion.assert_stopped(&minion.stop(&["--force"]));
}

/// Linux reads working directories from `/proc`, without `lsof`.
#[cfg(target_os = "macos")]
#[test]
fn fails_if_an_agents_directory_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;

    let mut minion = Running::start("");
    let mut worker = minion.switch_to_rebase("");
    worker.kill().unwrap();
    worker.wait().unwrap();
    let lsof = minion.fixture.root.path().join("bin/lsof");
    fs::write(&lsof, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&lsof, fs::Permissions::from_mode(0o700)).unwrap();

    let output = minion.stop(&[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        stderr.contains(&format!("PID {}:", minion.agent)),
        "{stderr}"
    );
    assert!(is_running(minion.agent), "signalled without knowing whose");
    assert_eq!(minion.fixture.minion().1["status"], "active");

    // Fails once, then works: the failure isn't remembered.
    fs::write(
        &lsof,
        "#!/bin/sh\n[ -e \"$HOME/failed\" ] || { touch \"$HOME/failed\"; exit 1; }\n\
         exec /usr/sbin/lsof \"$@\"\n",
    )
    .unwrap();
    minion.assert_stopped(&minion.stop(&[]));
    assert!(minion.fixture.home.join("failed").exists());
}

/// Nothing but the first `gru stop` ties this process to the Minion.
#[test]
fn force_kills_every_process_that_was_reported() {
    let mut minion = Running::start("");
    // In its own session, and orphaned once the agent has ended.
    let tool = "(trap '' TERM; exec perl -MPOSIX -e 'setsid(); $SIG{TERM} = \"IGNORE\"; \
                open(F, \">$ENV{HOME}/tool.tmp\"); print F $$; close F; \
                rename \"$ENV{HOME}/tool.tmp\", \"$ENV{HOME}/tool.pid\"; \
                chdir \"/\"; sleep 1 while 1') & trap '' TERM";
    let mut worker = minion.switch_to_rebase(tool);
    let tool = read_pid(&minion.fixture.home.join("tool.pid"));
    minion.cleanup.0.push(tool);

    let output = minion.stop(&[]);
    worker.wait().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    for pid in [minion.agent, tool] {
        assert!(stderr.contains(&format!("PID {pid}:")), "{stderr}");
    }

    // Now the tool has no parent that leads to it.
    let status = Command::new("kill")
        .args(["-9", &minion.agent.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    wait_until("the agent to end", || {
        (!is_running(minion.agent)).then_some(())
    });
    let output = minion.stop(&["--force"]);
    minion.assert_stopped(&output);
    assert!(!is_running(tool), "{output:?}");
}

/// The worker's lock is free once it has ended, but its agent may take a while.
#[test]
fn nothing_can_start_the_minion_while_its_agent_ends() {
    let mut minion = Running::start("");
    let mut worker = minion.switch_to_rebase("trap '' TERM");
    assert!(minion.lock_is_free(), "the stand-in worker takes no lock");

    let mut stop = minion
        .fixture
        .gru()
        .args(["stop", &minion.minion_id])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_until("the worker to end", || {
        (!is_running(minion.worker)).then_some(())
    });
    wait_until("the lock to be taken", || {
        (!minion.lock_is_free()).then_some(())
    });
    let (agent_running, stopping) = (is_running(minion.agent), stop.try_wait().unwrap());
    stop.wait().unwrap();
    worker.wait().unwrap();
    assert!(agent_running);
    assert!(stopping.is_none());
}

#[test]
fn attach_takes_over_from_a_worker_that_was_not_reaped() {
    let mut minion = Running::start("");
    let mut worker = minion.switch_to_rebase("");
    let marker = minion.fixture.home.join("attached");
    minion.install("claude", "#!/bin/sh\ntouch \"$HOME/attached\"\n");

    let output = minion
        .fixture
        .gru()
        .args(["attach", &minion.minion_id, "--no-auto-resume"])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    minion.assert_stopped_processes(&output);
    assert!(marker.exists(), "{output:?}");
    worker.wait().unwrap();
}

#[test]
fn stops_minion_without_registry_entry() {
    let minion = Running::start("");
    // Only Minions in the old layout, `<repo>/<minion ID>`, are found without
    // their entry.
    let checkout = minion.checkout();
    let repo_dir = checkout.ancestors().nth(3).unwrap();
    let old_layout = repo_dir.join(&minion.minion_id);
    fs::create_dir(&old_layout).unwrap();
    let moved = Command::new("git")
        .arg("-C")
        .arg(&checkout)
        .args(["worktree", "move"])
        .arg(&checkout)
        .arg(old_layout.join("checkout"))
        .output()
        .unwrap();
    assert!(moved.status.success(), "{moved:?}");

    let path = minion.fixture.home.join(".gru/state/minions.json");
    let mut registry: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    registry["minions"] = serde_json::json!({});
    fs::write(&path, serde_json::to_vec(&registry).unwrap()).unwrap();
    minion.assert_stopped_processes(&minion.stop(&[]));
}

/// Linux reads the process table from `/proc`, without `ps`.
#[cfg(target_os = "macos")]
#[test]
fn slow_first_look_does_not_use_up_the_time_to_stop() {
    let minion = Running::start("");
    // Longer than `--force` waits.
    minion.install(
        "ps",
        "#!/bin/sh\n[ -e \"$HOME/slow\" ] || { touch \"$HOME/slow\"; sleep 6; }\nexec /bin/ps \"$@\"\n",
    );
    minion.assert_stopped(&minion.stop(&["--force"]));
}

/// The test process adopts the agent, and nothing but the agent's environment
/// ties it to the Minion.
#[cfg(target_os = "linux")]
#[test]
fn stops_agent_adopted_by_an_unknown_subreaper() {
    // SAFETY: only sets an attribute of this process.
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
        0
    );
    let minion = Running::start("");
    let killed = Command::new("kill")
        .args(["-9", &minion.worker.to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    wait_until("the agent to be adopted", || {
        (parent_of(minion.agent) == std::process::id()).then_some(())
    });
    minion.edit_entry(|entry, _| entry["pid"] = serde_json::Value::Null);
    minion.assert_stopped(&minion.stop(&[]));
}
