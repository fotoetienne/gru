//! An offline `gru` with its own home directory, a local repository standing in
//! for github.com, and scripts in place of `gh` and `claude`.

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const ISSUE_URL: &str = "https://github.com/offline-fixture/gru-case/issues/42";

pub struct Fixture {
    pub root: tempfile::TempDir,
    pub home: PathBuf,
    repo: PathBuf,
    path: std::ffi::OsString,
}

impl Fixture {
    /// `claude` is the script that runs as the agent.
    pub fn new(claude: &str) -> Self {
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
        executable(&bin.join("claude"), claude);
        let path = env::join_paths(std::iter::once(bin).chain(env::split_paths(&path))).unwrap();
        Self {
            root: fixture,
            home,
            repo,
            path,
        }
    }

    /// A `gru` command that only sees the fixture.
    pub fn gru(&self) -> Command {
        let redirect = format!("url.{}.insteadOf", self.repo.display());
        let mut command = Command::new(env!("CARGO_BIN_EXE_gru"));
        command
            .current_dir(self.root.path())
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", &self.path)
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
            );
        command
    }

    /// The registry's only Minion: its ID and entry.
    pub fn minion(&self) -> (String, serde_json::Value) {
        let registry: serde_json::Value =
            serde_json::from_slice(&fs::read(self.home.join(".gru/state/minions.json")).unwrap())
                .unwrap();
        let minions = registry["minions"].as_object().unwrap();
        assert_eq!(minions.len(), 1);
        let (id, entry) = minions.iter().next().unwrap();
        (id.clone(), entry.clone())
    }
}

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
