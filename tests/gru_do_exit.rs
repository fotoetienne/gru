#![cfg(unix)]

mod common;

use common::{Fixture, ISSUE_URL};
use std::path::Path;

#[test]
fn foreground_do_reports_failed_worker_to_lab() {
    let fixture = Fixture::new(
        r#"#!/bin/sh
printf '%s\n' '{"type":"stream_event","event":{"type":"message_start","message":{"id":"fixture-agent","role":"assistant"}}}'
# The agent's exit code is also Gru's reserved "already running" code.
exit 3
"#,
    );
    let output = fixture
        .gru()
        .env("GRU_RETRY_PARENT", "lab")
        .args([
            "do",
            ISSUE_URL,
            "--agent",
            "claude",
            "--no-watch",
            "--ignore-deps",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (_, worker) = fixture.minion();
    assert_eq!(worker["orchestration_phase"], "failed");
    let events = Path::new(worker["worktree"].as_str().unwrap()).join("events.jsonl");
    assert!(events.metadata().unwrap().len() > 0);
    assert!(
        !stderr.contains("Worker exited before creating events file"),
        "{stderr}"
    );
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
}
