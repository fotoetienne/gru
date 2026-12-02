#![cfg(unix)]

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn git(repo: &Path, home: &Path, path: &std::ffi::OsStr, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(repo)
        .env_clear()
        .env("HOME", home)
        .env("PATH", path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn foreground_do_reports_failed_worker_to_lab() {
    let fixture = tempfile::tempdir().unwrap();
    let home = fixture.path().join("home");
    let bin = fixture.path().join("bin");
    let repo = fixture.path().join("repo");
    for dir in [&home, &bin, &repo] {
        fs::create_dir(dir).unwrap();
    }

    let path = env::var_os("PATH").unwrap();
    git(&repo, &home, &path, &["init", "-b", "main"]);
    fs::write(repo.join("README.md"), "Local fixture\n").unwrap();
    git(&repo, &home, &path, &["add", "--", "README.md"]);
    git(
        &repo,
        &home,
        &path,
        &[
            "-c",
            "user.name=Gru fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-m",
            "Base",
        ],
    );
    executable(
        &bin.join("gh"),
        r#"#!/bin/sh
if [ "$1" = --hostname ]; then shift 2; fi
case "$1 $2" in
    "issue view") printf '%s\n' '{"title":"Fixture","body":"Offline test","labels":[{"name":"gru:todo"}]}' ;;
    "api repos/offline-fixture/gru-case") printf '%s\n' 'main' ;;
esac
"#,
    );
    executable(
        &bin.join("claude"),
        r#"#!/bin/sh
printf '%s\n' '{"type":"stream_event","event":{"type":"message_start","message":{"id":"fixture-agent","role":"assistant"}}}'
# The agent's exit code is also Gru's reserved "already running" code.
exit 3
"#,
    );

    let test_path = env::join_paths(std::iter::once(bin).chain(env::split_paths(&path))).unwrap();
    let redirect = format!("url.{}.insteadOf", repo.display());
    let output = Command::new(env!("CARGO_BIN_EXE_gru"))
        .current_dir(fixture.path())
        .env_clear()
        .env("HOME", &home)
        .env("PATH", test_path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", &redirect)
        .env(
            "GIT_CONFIG_VALUE_0",
            "https://github.com/offline-fixture/gru-case.git",
        )
        .env("GIT_CONFIG_KEY_1", &redirect)
        .env(
            "GIT_CONFIG_VALUE_1",
            "https://github.com/offline-fixture/gru-case",
        )
        .env("GRU_RETRY_PARENT", "lab")
        .args([
            "do",
            "https://github.com/offline-fixture/gru-case/issues/42",
            "--agent",
            "claude",
            "--no-watch",
            "--ignore-deps",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let registry: serde_json::Value =
        serde_json::from_slice(&fs::read(home.join(".gru/state/minions.json")).unwrap()).unwrap();
    let minions = registry["minions"].as_object().unwrap();
    assert_eq!(minions.len(), 1);
    let worker = minions.values().next().unwrap();
    assert_eq!(worker["orchestration_phase"], "failed");
    let events = Path::new(worker["worktree"].as_str().unwrap()).join("events.jsonl");
    assert!(events.metadata().unwrap().len() > 0);
    assert!(
        !stderr.contains("Worker exited before creating events file"),
        "{stderr}"
    );
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
}
