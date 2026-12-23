mod agent;
mod agent_quota;
mod agent_registry;
mod agent_runner;
mod antigravity_backend;
mod barehand_backend;
mod build_jobs;
mod build_output;
mod check_source;
mod ci;
mod claude_backend;
mod claude_runner;
mod codex_backend;
mod commands;
mod config;
mod copilot_review;
mod dependencies;
mod disk_space;
mod display_utils;
mod feedback_trust;
mod file_lock;
mod gh_host;
mod git;
mod github;
mod graphql;
mod lab_log;
mod labels;
mod log_viewer;
mod mcp;
mod merge_judge;
mod merge_readiness;
mod minion;
mod minion_lock;
mod minion_registry;
mod minion_resolver;
mod pi_backend;
mod pr_monitor;
mod pr_state;
mod process_activity;
mod progress;
mod progress_comments;
mod prompt_loader;
mod prompt_renderer;
mod prompt_utils;
mod retry_queue;
mod session_claim;
mod shared_rate_limit;
mod shutdown;
mod silence_watchdog;
mod stream;
mod text_buffer;
mod tmux;
mod url_utils;
mod version_check;
mod workspace;
mod worktree_cleanup;
mod worktree_scanner;

use clap::{CommandFactory, Parser, Subcommand};
use commands::{
    attach, chat, clean, config_check, fix, init, lab, logs, path, pm, prompt, prompts, rebase,
    resume, review, status, stop, tail, upgrade,
};

/// Version string including git hash (e.g., "0.1.0 (abc1234)")
const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("GRU_GIT_HASH"), ")");

/// CLI structure for the Gru agent orchestrator
#[derive(Parser)]
#[command(name = "gru")]
#[command(version = VERSION)]
#[command(about = "Local-First LLM Agent Orchestrator", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Run in quiet mode (only show errors)
    #[arg(short, long, global = true)]
    quiet: bool,
}

/// Available commands for Gru
#[derive(Subcommand)]
enum Commands {
    #[command(about = "Initialize a repository for use with Gru")]
    Init {
        #[arg(
            help = "Repository to initialize: 'owner/repo' for GitHub, '.' for current directory, or a path. Defaults to current directory."
        )]
        repo: Option<String>,

        #[arg(
            long,
            help = "GitHub Enterprise Server hostname (e.g., ghe.example.com)"
        )]
        host: Option<String>,
    },
    #[command(about = "Start an interactive project-aware chat session")]
    Chat {
        #[arg(long, help = "Repository context as 'owner/repo'")]
        repo: Option<String>,

        #[arg(
            long,
            help = "Agent backend (barehand, claude, pi) or [agent.profiles.<name>] profile to use. Overrides [repos.\"<spec>\"] agent, [github_hosts.<name>] agent and [agent] default in config.toml. Only barehand, claude, and pi (and profiles using them) support interactive sessions."
        )]
        agent: Option<String>,

        #[arg(short, long, help = "Show additional context information")]
        verbose: bool,
    },
    #[command(about = "Start an interactive product manager session")]
    Pm {
        #[arg(help = "Optional prompt to start the session with")]
        prompt: Option<String>,

        #[arg(
            long,
            help = "Agent backend (barehand, claude, pi) or [agent.profiles.<name>] profile to use. Overrides [repos.\"<spec>\"] agent, [github_hosts.<name>] agent and [agent] default in config.toml. Only barehand, claude, and pi (and profiles using them) support interactive sessions."
        )]
        agent: Option<String>,

        #[arg(short, long, help = "Show additional context information")]
        verbose: bool,
    },
    #[command(about = "Start an interactive technical project manager session")]
    Tpm {
        #[arg(help = "Optional prompt to start the session with")]
        prompt: Option<String>,

        #[arg(
            long,
            help = "Agent backend (barehand, claude, pi) or [agent.profiles.<name>] profile to use. Overrides [repos.\"<spec>\"] agent, [github_hosts.<name>] agent and [agent] default in config.toml. Only barehand, claude, and pi (and profiles using them) support interactive sessions."
        )]
        agent: Option<String>,

        #[arg(short, long, help = "Show additional context information")]
        verbose: bool,
    },
    #[command(about = "Work on a GitHub issue", alias = "fix")]
    Do {
        #[arg(help = "Issue number or URL")]
        issue: String,

        #[arg(
            short,
            long,
            help = "Maximum duration for the task (e.g., '10s', '5m', '1h'). Exits with error if exceeded."
        )]
        timeout: Option<String>,

        #[arg(
            long,
            help = "Timeout for the automated PR review subprocess (e.g., '30m', '1h'). No timeout by default."
        )]
        review_timeout: Option<String>,

        #[arg(
            long,
            help = "Maximum duration for PR monitoring (e.g., '30m', '2h', '24h'). Defaults to 24 hours."
        )]
        monitor_timeout: Option<String>,

        #[arg(
            long,
            help = "Create a new Minion even if one already exists for this issue"
        )]
        force_new: bool,

        #[arg(
            long,
            help = "Agent backend (antigravity, barehand, claude, codex, pi) or [agent.profiles.<name>] profile to use. Overrides [repos.\"<spec>\"] agent, then [github_hosts.<name>] agent, then [agent] default, in config.toml (falls back to claude if unset). Ignored when resuming an existing Minion, which keeps its recorded agent."
        )]
        agent: Option<String>,

        #[arg(
            long,
            conflicts_with = "auto_merge",
            help = "Skip PR lifecycle monitoring after PR creation (fire-and-forget mode)"
        )]
        no_watch: bool,

        #[arg(
            long,
            conflicts_with = "no_watch",
            help = "Auto-merge PR when all readiness checks pass (adds gru:auto-merge label). Requires lifecycle monitoring (incompatible with --no-watch)."
        )]
        auto_merge: bool,

        #[arg(
            short = 'd',
            long,
            help = "Detach immediately after spawning the background worker (don't follow logs)"
        )]
        detach: bool,

        #[arg(
            long,
            conflicts_with = "detach",
            help = "Pause to review the assembled prompt before launching the agent"
        )]
        discuss: bool,

        #[arg(long, help = "Skip dependency checking entirely")]
        ignore_deps: bool,

        #[arg(
            long,
            help = "Don't let the Minion pause the issue to ask a question; it goes with its best guess"
        )]
        no_questions: bool,

        #[arg(
            long,
            hide = true,
            help = "Internal flag: run as background worker process for a previously-registered minion"
        )]
        worker: Option<String>,
    },
    #[command(
        about = "Hand an existing PR to a Minion to shepherd to merge",
        long_about = "Hand an existing PR to a Minion to shepherd to merge.\n\n\
The Minion checks out the PR's own branch and skips implementation: it fixes CI \
failures, responds to review comments and rebases on conflicts until the PR is merged. \
The PR must be in this repository (not a fork), link an issue (e.g. `Fixes #123`), and \
be authored by you unless --any-author is given."
    )]
    Adopt {
        #[arg(help = "PR number or URL")]
        pr: String,

        #[arg(
            short,
            long,
            help = "Maximum duration for each agent session (e.g., '10s', '5m', '1h')"
        )]
        timeout: Option<String>,

        #[arg(
            long,
            help = "Timeout for the automated PR review subprocess (e.g., '30m', '1h'). No timeout by default."
        )]
        review_timeout: Option<String>,

        #[arg(
            long,
            help = "Maximum duration for PR monitoring (e.g., '30m', '2h', '24h'). Defaults to 24 hours."
        )]
        monitor_timeout: Option<String>,

        #[arg(
            long,
            help = "Agent backend (antigravity, barehand, claude, codex, pi) or [agent.profiles.<name>] profile to use. Overrides [repos.\"<spec>\"] agent, then [github_hosts.<name>] agent, then [agent] default, in config.toml (falls back to claude if unset). Ignored when resuming an existing Minion, which keeps its recorded agent."
        )]
        agent: Option<String>,

        #[arg(
            long,
            help = "Auto-merge PR when all readiness checks pass (adds gru:auto-merge label)"
        )]
        auto_merge: bool,

        #[arg(
            short = 'd',
            long,
            help = "Detach immediately after spawning the background worker (don't follow logs)"
        )]
        detach: bool,

        #[arg(long, help = "Allow adopting a PR authored by someone else")]
        any_author: bool,
    },
    #[command(about = "View logs from a Minion's event stream", alias = "lg")]
    Logs {
        #[arg(help = "Minion ID, issue number, or PR number (e.g., M001, 42)")]
        id: String,

        #[arg(
            short = 'f',
            long = "follow",
            conflicts_with = "no_follow",
            help = "Force follow mode (replay + stream live events)"
        )]
        follow: bool,

        #[arg(
            long = "no-follow",
            conflicts_with = "follow",
            help = "Replay history only, don't follow live events"
        )]
        no_follow: bool,

        #[arg(long, help = "Output raw JSONL for piping/scripting")]
        raw: bool,

        #[arg(
            short = 'n',
            long = "lines",
            help = "Number of events to show (default: all for stopped, 20 before following for running)"
        )]
        lines: Option<usize>,
    },
    #[command(about = "Stream a Minion's event log (alias for 'logs')", hide = true)]
    Tail {
        #[arg(help = "Minion ID, issue number, or PR number (e.g., M0tk, 42)")]
        id: String,

        #[arg(
            long = "no-follow",
            help = "Don't follow live events, just replay history"
        )]
        no_follow: bool,

        #[arg(long, help = "Output raw JSONL for piping/scripting")]
        raw: bool,

        #[arg(
            short = 'n',
            long = "lines",
            help = "Number of events to show (default: all for stopped, 20 before following for running)"
        )]
        lines: Option<usize>,
    },
    #[command(about = "Review a GitHub pull request")]
    Review {
        #[arg(
            help = "PR number, URL, Minion ID, or issue number. Auto-detects from current worktree if omitted."
        )]
        pr: Option<String>,

        #[arg(
            long,
            help = "Agent backend (antigravity, barehand, claude, codex, pi) or [agent.profiles.<name>] profile to use. Overrides [repos.\"<spec>\"] agent, [github_hosts.<name>] agent and [agent] default in config.toml."
        )]
        agent: Option<String>,
    },
    #[command(about = "Rebase a Minion's branch onto the latest base branch")]
    Rebase {
        #[arg(
            help = "Issue number, PR number, Minion ID, or URL. Auto-detects from current worktree if omitted."
        )]
        target: Option<String>,

        #[arg(
            long,
            help = "Force-push the rebased branch to origin after a successful rebase"
        )]
        push: bool,

        #[arg(
            short,
            long,
            requires = "push",
            help = "Skip confirmation prompt before force-pushing (requires --push)"
        )]
        yes: bool,

        #[arg(
            short,
            long,
            help = "Maximum duration for Claude conflict resolution (e.g., '10m', '30m', '1h'). Defaults to 30 minutes."
        )]
        timeout: Option<String>,
    },
    #[command(about = "Get the filesystem path to a Minion's worktree")]
    Path {
        #[arg(help = "Minion ID, issue number, or PR number (e.g., M42, 42)")]
        id: String,
    },
    #[command(about = "Attach to a Minion's Claude session", alias = "at")]
    Attach {
        #[arg(help = "Minion ID, issue number, or PR number (e.g., M0tk, 42)")]
        id: String,

        #[arg(
            short = 'y',
            long,
            help = "Skip permission prompts (adds --dangerously-skip-permissions)"
        )]
        yolo: bool,

        #[arg(
            long,
            help = "Skip auto-resume prompt after exiting interactive session"
        )]
        no_auto_resume: bool,
    },
    #[command(about = "Resume a Minion in autonomous mode (stream monitoring + auto-PR)")]
    Resume {
        #[arg(help = "Minion ID, issue number, or PR number (e.g., M0tk, 42)")]
        id: String,

        #[arg(
            long,
            help = "Additional instructions for the agent when resuming (an error if the agent phase is already finished)"
        )]
        prompt: Option<String>,

        #[arg(
            short,
            long,
            help = "Maximum duration for the task (e.g., '10s', '5m', '1h'). Exits with error if exceeded."
        )]
        timeout: Option<String>,
    },
    #[command(about = "Clean up merged/closed worktrees")]
    Clean {
        #[arg(long, help = "Show what would be cleaned without removing")]
        dry_run: bool,
        #[arg(long, help = "Force removal without confirmation")]
        force: bool,
        #[arg(long, default_value = "main", help = "Base branch to check for merges")]
        base_branch: String,
    },
    #[command(about = "List active Minions", alias = "st")]
    Status {
        #[arg(help = "Optional ID to filter by (minion ID, issue number, or PR number)")]
        id: Option<String>,

        #[arg(short, long, help = "Show session ID, PID, and worktree path details")]
        verbose: bool,

        #[arg(short, long, help = "Show all entries including archived")]
        all: bool,
    },
    #[command(about = "Stop a running Minion")]
    Stop {
        #[arg(help = "Minion ID, issue number, or PR number (e.g., M0tk, 42)")]
        id: String,

        #[arg(long, help = "Force kill (SIGKILL instead of SIGTERM)")]
        force: bool,
    },
    #[command(about = "Run an ad-hoc prompt with an agent")]
    Prompt {
        #[arg(help = "Prompt text or prompt name to send to the agent")]
        prompt: String,

        #[arg(
            long,
            help = "Show detailed information about this prompt (description, parameters, source)",
            conflicts_with_all = ["issue", "pr", "no_worktree", "worktree", "params", "timeout", "agent"]
        )]
        info: bool,

        #[arg(
            short,
            long,
            help = "GitHub issue number or URL for context (populates {{ issue_number }}, {{ issue_title }}, {{ issue_body }})"
        )]
        issue: Option<String>,

        #[arg(
            long,
            conflicts_with = "worktree",
            help = "Skip automatic worktree setup when --issue or --pr is provided; run in CWD instead"
        )]
        no_worktree: bool,

        #[arg(
            short = 'w',
            long,
            conflicts_with = "no_worktree",
            value_name = "PATH",
            help = "Use an explicit worktree path instead of auto-creating one"
        )]
        worktree: Option<String>,

        #[arg(
            short,
            long,
            help = "GitHub PR number or URL for context (populates {{ pr_number }}, {{ pr_title }}, {{ pr_body }}, {{ review_comments }})"
        )]
        pr: Option<String>,

        #[arg(
            short = 'P',
            long = "param",
            help = "Custom parameter as key=value (can be repeated)",
            value_name = "KEY=VALUE"
        )]
        params: Vec<String>,

        #[arg(
            short,
            long,
            help = "Maximum duration for the task (e.g., '10s', '5m', '1h'). Exits with error if exceeded."
        )]
        timeout: Option<String>,

        #[arg(
            long,
            help = "Agent backend (antigravity, barehand, claude, codex, pi) or [agent.profiles.<name>] profile to use. Overrides [repos.\"<spec>\"] agent, [github_hosts.<name>] agent and [agent] default in config.toml."
        )]
        agent: Option<String>,
    },
    #[command(about = "List available prompts")]
    Prompts,
    #[command(about = "Start Gru as an MCP server")]
    Mcp {
        #[command(subcommand)]
        action: Option<McpAction>,
    },
    #[command(about = "Run Gru Lab in daemon mode to automatically work on issues")]
    Lab {
        #[arg(long, help = "Path to config file (default: ~/.gru/config.toml)")]
        config: Option<std::path::PathBuf>,

        #[arg(
            long,
            help = "Repositories to monitor (comma-separated, e.g., owner/repo1,owner/repo2)",
            value_delimiter = ',',
            num_args = 1..
        )]
        repos: Option<Vec<String>>,

        #[arg(long, help = "Polling interval in seconds (overrides config)")]
        poll_interval: Option<u64>,

        #[arg(long, help = "Maximum concurrent Minion slots (overrides config)")]
        slots: Option<usize>,

        #[arg(
            long,
            help = "Don't resume interrupted Minions or ones whose question was answered"
        )]
        no_resume: bool,

        #[arg(
            long,
            help = "Kill running Minions on shutdown (default: detach and let them continue)"
        )]
        stop_minions: bool,
    },
    #[command(about = "Work with the config file")]
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    #[command(about = "Upgrade Gru to the latest GitHub release")]
    Upgrade {
        #[arg(
            long,
            help = "Only check whether a newer version is available (exits 10 if one is, 0 if not)"
        )]
        check: bool,

        #[arg(long, help = "Reinstall even if already on the latest version")]
        force: bool,
    },
    #[command(about = "Generate shell completions", hide = true)]
    Completions { shell: clap_complete::Shell },
}

/// Config file subcommands
#[derive(Subcommand)]
enum ConfigAction {
    #[command(
        about = "Validate the config file, report unknown keys, and show which agents it selects",
        long_about = "Validate the config file, report unknown keys, and show which agents it selects.\n\n\
Checks what `gru lab` checks at startup, without starting anything or contacting GitHub. Exits \
with 1 if the file is missing or has errors or unknown keys, and with 0 if there are only warnings."
    )]
    Check {
        #[arg(
            long,
            value_name = "PATH",
            help = "Config file to check (default: $GRU_CONFIG_PATH, or else ~/.gru/config.toml; `gru lab` ignores that variable)"
        )]
        config: Option<std::path::PathBuf>,
    },
}

/// MCP server subcommands
#[derive(Subcommand)]
enum McpAction {
    #[command(about = "Register Gru as an MCP server in ~/.claude.json")]
    Install,
    #[command(about = "Remove Gru MCP server from ~/.claude.json")]
    Uninstall,
}

fn main() {
    // Must run before the tokio runtime spawns worker threads: clearing an env
    // var is not thread-safe (and is `unsafe` in edition 2024).
    minion_lock::capture_inherited_fd_from_env();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to build tokio runtime")
        .block_on(async_main());
}

async fn async_main() {
    let cli = Cli::parse();

    // Initialize logger based on quiet flag
    let log_filter = if cli.quiet { "error" } else { "warn" };
    // TeeLogger prints exactly what env_logger would, and also copies records
    // into ~/.gru/state/logs/lab.log once `gru lab` turns that file on (#986).
    let terminal_logger =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(log_filter))
            .format_timestamp(None)
            .build();
    lab_log::TeeLogger::new(terminal_logger)
        .install()
        .expect("logger already initialized");

    // A worker spawned by `gru do` / `gru lab` starts with its parent's
    // learned GitHub endpoints (issue #938).
    github::import_gh_endpoints_from_env();

    let result = match cli.command {
        Commands::Init { repo, host } => {
            init::handle_init(repo.unwrap_or_else(|| ".".to_string()), host).await
        }
        Commands::Chat {
            repo,
            agent,
            verbose,
        } => chat::handle_chat(repo, agent, verbose).await,
        Commands::Pm {
            prompt,
            agent,
            verbose,
        } => pm::handle_pm(prompt, agent, verbose).await,
        Commands::Tpm {
            prompt,
            agent,
            verbose,
        } => pm::handle_tpm(prompt, agent, verbose).await,
        Commands::Do {
            issue,
            timeout,
            review_timeout,
            monitor_timeout,
            force_new,
            agent,
            no_watch,
            auto_merge,
            detach,
            discuss,
            ignore_deps,
            no_questions,
            worker,
        } => {
            fix::handle_fix(
                &issue,
                fix::FixOptions {
                    timeout,
                    review_timeout,
                    monitor_timeout,
                    quiet: cli.quiet,
                    force_new,
                    agent,
                    no_watch,
                    auto_merge,
                    detach,
                    discuss,
                    ignore_deps,
                    no_questions,
                    worker,
                },
            )
            .await
        }
        Commands::Adopt {
            pr,
            timeout,
            review_timeout,
            monitor_timeout,
            agent,
            auto_merge,
            detach,
            any_author,
        } => {
            fix::handle_adopt(
                &pr,
                fix::AdoptOptions {
                    timeout,
                    review_timeout,
                    monitor_timeout,
                    quiet: cli.quiet,
                    agent,
                    auto_merge,
                    detach,
                    any_author,
                },
            )
            .await
        }
        Commands::Logs {
            id,
            follow,
            no_follow,
            raw,
            lines,
        } => logs::handle_logs(id, follow, no_follow, raw, lines, cli.quiet).await,
        Commands::Tail {
            id,
            no_follow,
            raw,
            lines,
        } => tail::handle_tail(id, no_follow, raw, lines, cli.quiet).await,
        Commands::Review { pr, agent } => review::handle_review(pr, agent).await,
        Commands::Rebase {
            target,
            push,
            yes,
            timeout,
        } => rebase::handle_rebase(target, push, yes, timeout.as_deref()).await,
        Commands::Path { id } => path::handle_path(id).await,
        Commands::Attach {
            id,
            yolo,
            no_auto_resume,
        } => attach::handle_attach(id, yolo, no_auto_resume, cli.quiet).await,
        Commands::Resume {
            id,
            prompt,
            timeout,
        } => resume::handle_resume(id, prompt, timeout, cli.quiet).await,
        Commands::Clean {
            dry_run,
            force,
            base_branch,
        } => clean::handle_clean(dry_run, force, &base_branch).await,
        Commands::Status { id, verbose, all } => status::handle_status(id, verbose, all).await,
        Commands::Stop { id, force } => stop::handle_stop(id, force).await,
        Commands::Prompt {
            prompt,
            info,
            issue,
            pr,
            no_worktree,
            worktree,
            params,
            timeout,
            agent,
        } => {
            if info {
                prompt::handle_prompt_info(&prompt).await
            } else {
                prompt::handle_prompt(
                    &prompt,
                    prompt::PromptOptions {
                        issue,
                        pr,
                        no_worktree,
                        worktree,
                        params,
                        timeout,
                        quiet: cli.quiet,
                        agent,
                    },
                )
                .await
            }
        }
        Commands::Prompts => prompts::handle_prompts().await,
        Commands::Mcp { action } => match action {
            None => commands::mcp::handle_mcp_server().await,
            Some(McpAction::Install) => commands::mcp::handle_mcp_install().await,
            Some(McpAction::Uninstall) => commands::mcp::handle_mcp_uninstall().await,
        },
        Commands::Lab {
            config,
            repos,
            poll_interval,
            slots,
            no_resume,
            stop_minions,
        } => lab::handle_lab(config, repos, poll_interval, slots, no_resume, stop_minions).await,
        Commands::Config {
            action: ConfigAction::Check { config },
        } => config_check::handle_config_check(config, cli.quiet),
        Commands::Upgrade { check, force } => upgrade::handle_upgrade(check, force).await,
        Commands::Completions { shell } => {
            clap_complete::generate(shell, &mut Cli::command(), "gru", &mut std::io::stdout());
            Ok(0)
        }
    };

    // Handle any errors that occurred
    match result {
        Ok(exit_code) => std::process::exit(exit_code),
        Err(e) => {
            log::error!("{:#}", e);
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readme_mentions_all_cli_subcommands() {
        let readme = include_str!("../README.md");
        let cmd = Cli::command();

        let mut missing = Vec::new();
        for sub in cmd.get_subcommands() {
            if sub.is_hide_set() {
                continue;
            }
            let name = sub.get_name();
            // Check for "gru <name>" followed by a non-alphanumeric character
            // (word boundary) to avoid "gru prompt" matching "gru prompts"
            let pattern = format!("gru {name}");
            let found = readme.match_indices(&pattern).any(|(i, _)| {
                let after = i + pattern.len();
                after >= readme.len() || !readme.as_bytes()[after].is_ascii_alphanumeric()
            });
            if !found {
                missing.push(name.to_string());
            }
        }

        assert!(
            missing.is_empty(),
            "README.md is missing documentation for these CLI subcommands: {:?}",
            missing
        );
    }

    #[test]
    fn completions_generates_nonempty_output() {
        let mut buf = Vec::new();
        clap_complete::generate(
            clap_complete::Shell::Bash,
            &mut Cli::command(),
            "gru",
            &mut buf,
        );
        assert!(
            !buf.is_empty(),
            "bash completions output should not be empty"
        );
    }
}
