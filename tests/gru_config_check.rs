//! `gru config check`: exit codes, and what it prints.
#![cfg(unix)]

#[allow(dead_code)] // Not every test file uses all helpers.
mod common;

use common::Fixture;
use std::fs;
use std::process::Command;

fn fixture(config: &str) -> Fixture {
    let fixture = Fixture::new("#!/bin/sh\n");
    fs::create_dir(fixture.home.join(".gru")).unwrap();
    fs::write(fixture.home.join(".gru/config.toml"), config).unwrap();
    fixture
}

/// Exit code, stdout, stderr.
fn run(command: &mut Command) -> (i32, String, String) {
    let output = command.output().unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn check(fixture: &Fixture) -> Command {
    let mut command = fixture.gru();
    command.args(["config", "check"]);
    command
}

#[test]
fn valid_config() {
    let fixture = fixture("[daemon]\nrepos = [\"o/r\"]\n[agent.claude]\nmodel = \"opus\"\n");
    let (code, stdout, stderr) = run(&mut check(&fixture));
    assert_eq!(code, 0, "{stdout}\n{stderr}");
    assert_eq!(stderr, "");
    let row = stdout.lines().find(|l| l.starts_with("o/r ")).unwrap();
    let columns: Vec<&str> = row.split_whitespace().collect();
    assert_eq!(columns, ["o/r", "claude", "claude", "claude", "opus"]);
    assert!(!stdout.contains("daemon.repos"), "{stdout}");
    // Nothing was started or created.
    assert_eq!(fs::read_dir(fixture.home.join(".gru")).unwrap().count(), 1);
}

#[test]
fn config_without_repos_is_valid() {
    let (code, stdout, _) = run(&mut check(&fixture("")));
    assert_eq!(code, 0);
    assert!(stdout.contains("`gru lab` won't start"), "{stdout}");
}

#[test]
fn validation_error() {
    let (code, stdout, stderr) = run(&mut check(&fixture("[daemon]\nmax_slots = 0\n")));
    assert_eq!(code, 1);
    assert!(stderr.contains("max_slots must be at least 1"), "{stderr}");
    assert!(!stdout.contains("is valid"), "{stdout}");
}

#[test]
fn unknown_keys() {
    let fixture = fixture("[daemon]\nmax_slotz = 9\n");
    let (code, _, stderr) = run(check(&fixture).arg("--quiet"));
    assert_eq!(code, 1);
    assert!(stderr.contains("daemon.max_slotz"), "{stderr}");
}

#[test]
fn missing_binary_is_only_a_warning() {
    let fixture = fixture("[agent.claude]\nbinary = \"/no/such/claude\"\n");
    let (code, _, stderr) = run(&mut check(&fixture));
    assert_eq!(code, 0);
    assert!(
        stderr.contains("'/no/such/claude' doesn't exist"),
        "{stderr}"
    );
}

#[test]
fn missing_file() {
    let fixture = Fixture::new("#!/bin/sh\n");
    let (code, _, stderr) = run(&mut check(&fixture));
    assert_eq!(code, 1);
    assert!(stderr.contains("No config file at"), "{stderr}");
    assert!(stderr.contains(".gru/config.toml"), "{stderr}");
}

#[test]
fn empty_config_path_variable() {
    let (code, _, stderr) = run(check(&fixture("")).env("GRU_CONFIG_PATH", ""));
    assert_eq!(code, 1);
    assert!(
        stderr.contains("GRU_CONFIG_PATH is set but empty"),
        "{stderr}"
    );
}

#[test]
fn config_flag_and_env_choose_the_file() {
    let fixture = fixture("[daemon]\nmax_slots = 0\n");
    let good = fixture.root.path().join("good.toml");
    fs::write(&good, "").unwrap();
    let (code, ..) = run(check(&fixture).env("GRU_CONFIG_PATH", &good));
    assert_eq!(code, 0);
    let (code, ..) = run(check(&fixture)
        .env("GRU_CONFIG_PATH", "/no/such/file")
        .arg("--config")
        .arg(&good));
    assert_eq!(code, 0);
}

#[test]
fn lab_warns_about_unknown_keys_and_starts() {
    use std::io::{BufRead, BufReader};

    let fixture = fixture(
        "[daemon]\nrepos = [\"offline-fixture/gru-case\"]\nmax_slotz = 9\n\
         [github_hosts.corp]\nhost = \"ghe.corp.com\"\nweb_urll = \"x\"\n",
    );
    let mut lab = fixture
        .gru()
        .arg("lab")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Printed after the warnings, once the Lab is up.
    let started = BufReader::new(lab.stdout.take().unwrap())
        .lines()
        .any(|line| line.unwrap().contains("Press Ctrl-C to stop"));
    lab.kill().unwrap();
    lab.wait().unwrap();
    assert!(started);
    let log = fs::read_to_string(fixture.home.join(".gru/state/logs/lab.log")).unwrap();
    for key in ["daemon.max_slotz", "github_hosts.corp.web_urll"] {
        assert_eq!(log.matches(key).count(), 1, "{log}");
    }
}
