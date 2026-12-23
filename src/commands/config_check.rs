//! `gru config check`: validates the config file like `gru lab` does at startup,
//! reports keys Gru doesn't know, and shows the agents the config selects.

use crate::agent_registry::resolve_agent_with_config;
use crate::config::{
    current_config_path, deserialize_with_unknown_keys, format_key_path, redact,
    AgentProfileConfig, LabConfig, RepoConfig,
};
use anyhow::{Context, Result};
use once_cell::sync::Lazy;
use regex::Regex;
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};

/// Handles `gru config check`. Returns 1 if the file has errors or unknown keys.
pub(crate) fn handle_config_check(path: Option<PathBuf>, quiet: bool) -> Result<i32> {
    let path = path
        .or_else(current_config_path)
        .context("Failed to determine home directory")?;
    // clap rejects an empty `--config`.
    if path.as_os_str().is_empty() {
        anyhow::bail!(
            "{} is set but empty. Unset it to check ~/.gru/config.toml, or use --config",
            crate::labels::GRU_CONFIG_PATH_ENV
        );
    }
    let shown = path.display();
    if !path
        .try_exists()
        .with_context(|| format!("Failed to check config file {shown}"))?
    {
        anyhow::bail!("No config file at {shown}, so there is nothing to check");
    }
    let contents = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read config file: {shown}"))?;

    let report = check(&contents);
    if !quiet {
        println!("Config file: {shown}");
        if !report.agents.is_empty() {
            println!();
            print_agents(&report.agents);
            println!();
        }
        for note in &report.notes {
            println!("ℹ️  {note}");
        }
        for warning in &report.warnings {
            eprintln!("⚠️  {warning}");
        }
    }
    for error in &report.errors {
        eprintln!("❌ {error}");
    }
    if !report.errors.is_empty() {
        return Ok(1);
    }
    if !quiet {
        println!("✅ The config is valid");
    }
    Ok(0)
}

#[derive(Default)]
struct Report {
    /// Validation errors and unknown keys.
    errors: Vec<String>,
    warnings: Vec<String>,
    notes: Vec<String>,
    /// Empty if the config can't be loaded.
    agents: Vec<AgentRow>,
}

/// An agent the config selects, resolved like for a Minion.
struct AgentRow {
    used_for: String,
    agent: String,
    backend: String,
    binary: String,
    model: Option<String>,
}

fn check(contents: &str) -> Report {
    let mut report = Report::default();

    let mut table: toml::Table = match toml::from_str(contents) {
        Ok(table) => table,
        Err(e) => {
            report.errors.push(describe_toml_error(&e, contents, &[]));
            return report;
        }
    };
    let mut values = Vec::new();
    for value in table.values() {
        collect_strings(value, &mut values);
    }

    // In these tables an unknown key fails the whole load, with an error that
    // doesn't say where the key is. Take them out, to name them all and to check
    // the rest.
    let mut rejected = take_unknown_keys::<RepoConfig>(&mut table, &["repos"]);
    rejected.extend(take_unknown_keys::<AgentProfileConfig>(
        &mut table,
        &["agent", "profiles"],
    ));
    for key in &rejected {
        report.errors.push(format!(
            "Unknown key: {key} (Gru can't load the config with it)"
        ));
    }

    let config = match deserialize_with_unknown_keys(toml::Value::Table(table)) {
        Ok((config, ignored)) => {
            for key in ignored {
                report
                    .errors
                    .push(format!("Unknown key: {key} (Gru ignores it)"));
            }
            config
        }
        Err(e) => {
            report
                .errors
                .push(describe_toml_error(&e, contents, &values));
            return report;
        }
    };
    if let Err(e) = config.validate_settings() {
        report.errors.push(describe_validation_error(&e));
        return report;
    }

    if config.daemon.repos.is_empty() {
        report.notes.push(
            "daemon.repos is empty. `gru do` doesn't need it, but `gru lab` won't start without it."
                .to_string(),
        );
    }
    report.warnings.extend(
        config
            .repo_override_warnings()
            .iter()
            .map(|warning| redact(warning)),
    );

    // With a rejected key, nothing runs with this config.
    if rejected.is_empty() {
        match resolve_agents(&config) {
            Ok(agents) => {
                report.warnings.extend(binary_warnings(&agents));
                report.agents = agents;
            }
            Err(e) => report.errors.push(redact(&format!("{e:#}"))),
        }
    }
    report
}

/// Removes the keys that `T` rejects as unknown from every table in the table
/// at `parent`, and returns their paths.
fn take_unknown_keys<T: DeserializeOwned>(table: &mut toml::Table, parent: &[&str]) -> Vec<String> {
    let mut entries = table;
    for key in parent {
        match entries.get_mut(*key).and_then(|value| value.as_table_mut()) {
            Some(child) => entries = child,
            None => return Vec::new(),
        }
    }
    let mut unknown = Vec::new();
    for (name, entry) in entries.iter_mut() {
        let Some(entry) = entry.as_table_mut() else {
            continue;
        };
        let keys: Vec<String> = entry
            .iter()
            .filter(|(key, value)| is_unknown_key::<T>(key, value))
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            entry.remove(&key);
            let mut path = parent.to_vec();
            path.extend([name.as_str(), key.as_str()]);
            unknown.push(format_key_path(&path));
        }
    }
    unknown
}

fn is_unknown_key<T: DeserializeOwned>(key: &str, value: &toml::Value) -> bool {
    let table = toml::Table::from_iter([(key.to_string(), value.clone())]);
    table
        .try_into::<T>()
        .is_err_and(|e| e.message().starts_with("unknown field"))
}

/// Every agent the config selects: the defaults, those of hosts, and those of
/// each repo in `daemon.repos` and `[repos.*]`.
fn resolve_agents(config: &LabConfig) -> Result<Vec<AgentRow>> {
    let mut rows = Vec::new();
    let mut add = |used_for: String, name: &str| -> Result<()> {
        let resolved = resolve_agent_with_config(name, Some(config))?;
        rows.push(AgentRow {
            used_for: redact(&used_for),
            agent: name.to_string(),
            binary: resolved.backend.binary().to_string(),
            model: resolved.backend.model().map(str::to_string),
            backend: resolved.backend_name,
        });
        Ok(())
    };

    add("default".to_string(), &config.agent.default)?;
    if let Some(name) = &config.agent.review_agent {
        add("default (review)".to_string(), name)?;
    }
    if let Some(name) = &config.agent.quota_fallback {
        add("quota fallback".to_string(), name)?;
    }

    let mut hosts: Vec<_> = config.github_hosts.iter().collect();
    hosts.sort_by_key(|(name, _)| *name);
    for (name, host) in hosts {
        if let Some(agent) = &host.agent {
            add(format!("host {name}"), agent)?;
        }
        if let Some(agent) = &host.review_agent {
            add(format!("host {name} (review)"), agent)?;
        }
    }

    for (spec, (host, owner, repo)) in config.configured_repos() {
        add(
            spec.to_string(),
            config.default_agent_for_repo(&host, &owner, &repo),
        )?;
        if let Some(name) = config.review_agent_for_repo(&host, &owner, &repo) {
            add(format!("{spec} (review)"), name)?;
        }
    }
    Ok(rows)
}

fn print_agents(agents: &[AgentRow]) {
    let mut lines = vec![["USED FOR", "AGENT", "BACKEND", "BINARY", "MODEL"]];
    lines.extend(agents.iter().map(|row| {
        [
            row.used_for.as_str(),
            &row.agent,
            &row.backend,
            &row.binary,
            row.model.as_deref().unwrap_or("(set by the agent's CLI)"),
        ]
    }));
    let width = |column: usize| {
        let widths = lines.iter().map(|line| line[column].chars().count());
        widths.max().unwrap_or(0)
    };
    let widths = [width(0), width(1), width(2), width(3)];
    for [used_for, agent, backend, binary, model] in &lines {
        println!(
            "{used_for:<w0$}  {agent:<w1$}  {backend:<w2$}  {binary:<w3$}  {model}",
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
        );
    }
}

/// One warning per agent whose binary can't be run.
fn binary_warnings(agents: &[AgentRow]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    agents
        .iter()
        .filter(|row| seen.insert(&row.agent))
        .filter_map(|row| {
            let problem = binary_problem(&row.binary)?;
            let uses: Vec<&str> = agents
                .iter()
                .filter(|other| other.agent == row.agent)
                .map(|other| other.used_for.as_str())
                .collect();
            Some(format!(
                "Agent '{}' (used for: {}): binary '{}' {problem}",
                row.agent,
                uses.join(", "),
                row.binary
            ))
        })
        .collect()
}

fn binary_problem(binary: &str) -> Option<&'static str> {
    let path = Path::new(binary);
    if path.is_relative() && path.components().count() > 1 {
        return Some(
            "is a relative path, which is looked up in each Minion's worktree. Use an absolute \
             path (`~` isn't expanded)",
        );
    }
    if which::which(binary).is_ok() {
        None
    } else if path.is_relative() {
        Some("isn't in PATH or isn't executable")
    } else if path.exists() {
        Some("isn't an executable file")
    } else {
        Some("doesn't exist")
    }
}

fn collect_strings(value: &toml::Value, strings: &mut Vec<String>) {
    match value {
        toml::Value::String(text) => strings.push(text.clone()),
        toml::Value::Array(array) => array.iter().for_each(|v| collect_strings(v, strings)),
        toml::Value::Table(table) => table.values().for_each(|v| collect_strings(v, strings)),
        _ => {}
    }
}

/// Validation errors name the setting. This leaves out a rejected value
/// (`Got '...'`), which may be a secret in the wrong place.
fn describe_validation_error(error: &anyhow::Error) -> String {
    static REJECTED: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s) Got '.*'\.?").unwrap());
    redact(&REJECTED.replace(&format!("{error:#}"), ""))
}

/// Describes a TOML error by its position or key. Unlike the error's own text,
/// this leaves out the line and string values, which may contain a secret.
/// `values` are the strings in the file, which Gru's own errors may quote.
fn describe_toml_error(error: &toml::de::Error, contents: &str, values: &[String]) -> String {
    static STRING_VALUE: Lazy<Regex> = Lazy::new(|| Regex::new(r#"(?s)string ".*""#).unwrap());

    let full = error.to_string();
    let message = match error.span() {
        Some(span) => {
            let before = contents.get(..span.start).unwrap_or(contents);
            let line = before.matches('\n').count() + 1;
            let column = before.chars().rev().take_while(|c| *c != '\n').count() + 1;
            format!("line {line}, column {column}: {}", error.message())
        }
        // Without a position, that text is the message and the key.
        None => full.trim_end().replace("\nin `", " in `"),
    };
    let mut message = STRING_VALUE.replace_all(&message, "string").into_owned();
    for value in values.iter().map(|v| v.trim()).filter(|v| !v.is_empty()) {
        for quote in ['\'', '`'] {
            message = message.replace(&format!("{quote}{value}{quote}"), "(value hidden)");
        }
    }
    format!("Can't parse the config: {}", redact(&message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_name_unknown_keys_in_every_table_along_with_other_errors() {
        let report = check(
            "[daemon]\nmax_slotz = 9\nmax_slots = 0\n[repos.\"o/r\"]\nagnet = \"pi\"\n\
             [agent.profiles.fast]\nbackend = \"claude\"\nmodle = \"x\"\n",
        );
        let errors = report.errors.join("\n");
        assert_eq!(report.errors.len(), 4, "{errors}");
        for expected in [
            "key: daemon.max_slotz (Gru ignores it)",
            "key: repos.\"o/r\".agnet (Gru can't load",
            "key: agent.profiles.fast.modle (Gru can't load",
            "max_slots must be at least 1",
        ] {
            assert!(errors.contains(expected), "{errors}");
        }
        assert!(report.agents.is_empty());
    }

    #[test]
    fn wrong_types_name_the_key() {
        let errors = check("[daemon]\nmax_slots = true\n").errors;
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("in `daemon.max_slots`"), "{errors:?}");
        // A known key with a wrong type isn't an unknown key.
        let errors = check("[repos.\"o/r\"]\nagent = 1\n").errors;
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("invalid type"), "{errors:?}");
    }

    #[test]
    fn syntax_errors_name_the_position() {
        let errors = check("[agent]\ndefault = claude\n").errors;
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("line 2, column 11"), "{errors:?}");
    }

    #[test]
    fn secrets_are_not_shown() {
        for toml in [
            "[agent.barehand]\napi_key_env = sk-secret\n",
            "[agent.barehand]\napi_key_env = \"sk-secret\n",
            "[agent.barehand]\napi_key = \"sk-secret\"\n",
            "[agent.barehand]\napi_key_env = \"sk-secret\"\napi_base = \"https://u:sk-secret@h.com\"\n",
            "[agent.barehand]\nmax_turns = \"sk-\\\"secret\"\n",
            "[agent.profiles.p]\nbackend = \"claude\"\nsk = \"sk-secret\"\n",
            "[daemon]\nrepos = [\"https://sk-secret@github.com/o/r\"]\n",
            "[daemon]\nrepos = [\"sk-secret@github.com/o/r\"]\n",
            "[agent]\nquestion_timeout = \" sk-secret \"\n",
            "[merge]\npolicy_mode = \"sk-secret\"\n",
            "[agent.barehand]\nprovider = \"sk-'secret\"\n",
            "[agent.pi]\nthinking = \"sk-secret\"\n",
            "[daemon]\nrepos = [\"https://u:secret'secret@github.com/o/r\"]\n",
            "[daemon]\nrepos = [\"u:secret'secret@github.com/o/r\"]\n",
            "[repos.\"https://u:secret'secret@h.com/o/r\"]\nagnet = \"x\"\n",
            "[repos.\"https://u:sk-secret@h.com/o/r\"]\nagnet = \"x\"\n",
            "\"https://u:sk-secret@h.com\" = 1\n",
            "[github_hosts.a]\nhost = \"a.com\"\nweb_url = \"https://sk-secret@b\"\n",
        ] {
            let report = check(toml);
            let mut shown = [report.errors, report.warnings, report.notes].concat();
            for row in report.agents {
                shown.extend([row.used_for, row.agent, row.binary]);
                shown.extend(row.model);
            }
            let shown = shown.join("\n");
            assert!(!shown.contains("secret"), "{toml}\n{shown}");
        }
    }

    #[test]
    fn hidden_values_leave_a_useful_message() {
        for (toml, expected) in [
            (
                "[agent]\nquestion_timeout = \"soon\"\n",
                "invalid question_timeout (value hidden): use a duration like \"30m\"",
            ),
            (
                "[agent.pi]\nthinking = \"lots\"\n",
                "agent.pi.thinking must be one of: off,",
            ),
        ] {
            let errors = check(toml).errors;
            assert_eq!(errors.len(), 1);
            assert!(errors[0].contains(expected), "{errors:?}");
        }
    }

    #[test]
    fn agents_are_resolved_per_repo_and_host() {
        let report = check(
            "[github_hosts.corp]\nhost = \"ghe.corp.com\"\nagent = \"fast\"\n\
             [daemon]\nrepos = [\"o/r\", \"corp:x/y\"]\n\
             [repos.\"a/b\"]\nagent = \"codex\"\nreview_agent = \"pi\"\n\
             [agent.pi]\nbinary = \"/no/pi\"\n\
             [agent.profiles.fast]\nbackend = \"claude\"\nmodel = \"haiku\"\n",
        );
        assert_eq!(report.errors, Vec::<String>::new());
        let rows: Vec<String> = report
            .agents
            .iter()
            .map(|r| {
                let model = r.model.as_deref().unwrap_or("-");
                format!(
                    "{}|{}|{}|{}|{model}",
                    r.used_for, r.agent, r.backend, r.binary
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                "default|claude|claude|claude|-",
                "host corp|fast|claude|claude|haiku",
                "o/r|claude|claude|claude|-",
                "corp:x/y|fast|claude|claude|haiku",
                "a/b|codex|codex|codex|-",
                "a/b (review)|pi|pi|/no/pi|-",
            ]
        );
    }

    #[test]
    fn review_agent_is_shown_for_each_repo() {
        let report = check(
            "[agent]\nreview_agent = \"codex\"\n\
             [github_hosts.corp]\nhost = \"ghe.corp.com\"\nreview_agent = \"pi\"\n\
             [daemon]\nrepos = [\"corp:x/y\", \"corp:x/z\"]\n\
             [repos.\"corp:x/y\"]\nreview_agent = \"codex\"\n",
        );
        let review_agent = |used_for: &str| {
            let row = report.agents.iter().find(|r| r.used_for == used_for);
            row.map(|r| r.agent.as_str())
        };
        assert_eq!(review_agent("corp:x/y (review)"), Some("codex"));
        assert_eq!(review_agent("corp:x/z (review)"), Some("pi"));
    }

    #[test]
    fn relative_and_non_executable_binaries_are_problems() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("agent");
        std::fs::write(&file, "").unwrap();
        for (binary, expected) in [
            (file.to_str().unwrap(), "isn't an executable file"),
            (dir.path().to_str().unwrap(), "isn't an executable file"),
            ("/no/such/agent", "doesn't exist"),
            ("no-such-agent-binary", "isn't in PATH"),
            ("~/bin/agent", "relative path"),
            ("./agent", "relative path"),
        ] {
            let problem = binary_problem(binary).unwrap();
            assert!(problem.contains(expected), "{binary}: {problem}");
        }
        assert_eq!(binary_problem("/bin/sh"), None);
        assert_eq!(binary_problem("sh"), None);
    }
}
