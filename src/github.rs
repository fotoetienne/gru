use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::process::Output;
use tokio::process::Command;
use tokio::time::Duration;

use crate::labels;
use crate::shutdown::{ShutdownSignal, SleepOutcome};

/// Default maximum number of retry attempts for GitHub API calls.
pub(crate) const DEFAULT_MAX_RETRIES: u32 = 5;
const BASE_DELAY_SECS: u64 = 2;
const MAX_DELAY_SECS: u64 = 60;

/// Default timeout for `gh` CLI commands (seconds).
/// Prevents `gru status` and other commands from hanging indefinitely
/// when `gh` calls fail slowly (e.g., querying non-existent issues).
pub(crate) const GH_TIMEOUT_SECS: u64 = 30;
/// Per-attempt timeout for `--paginate` calls (many requests per process).
pub(crate) const GH_PAGINATE_TIMEOUT_SECS: u64 = 180;

/// Build a `"owner/repo"` slug from separate components.
pub(crate) fn repo_slug(owner: &str, repo: &str) -> String {
    format!("{}/{}", owner, repo)
}

/// Infer GitHub hostname from repository owner.
///
/// This is a fallback heuristic used when the host isn't known from a URL.
/// Prefer using the host from `parse_github_remote` or `parse_github_url` when available,
/// or passing the host explicitly.
///
/// Checks `daemon.repos` config entries for an owner match with an explicit GHE host.
/// Falls back to `github.com` for unknown owners.
///
/// # Arguments
/// * `owner` - Repository owner (user or organization)
/// * `config` - Optional pre-loaded config. When `None`, falls back to
///   [`crate::config::try_load_host_config`].
///
/// Returns the appropriate GitHub hostname
pub(crate) fn infer_github_host(owner: &str, config: Option<&crate::config::LabConfig>) -> String {
    // Check daemon.repos config for an explicit host for this owner
    let loaded = if config.is_none() {
        crate::config::try_load_host_config()
    } else {
        None
    };
    let cfg = config.or(loaded.as_ref());
    if let Some(cfg) = cfg {
        for repo_spec in &cfg.daemon.repos {
            if let Some((host, repo_owner, _repo)) =
                crate::config::parse_repo_entry_with_hosts(repo_spec, &cfg.github_hosts)
            {
                if repo_owner == owner && host != "github.com" {
                    return host;
                }
            }
        }
    }

    "github.com".to_string()
}

/// Creates a pre-configured `tokio::process::Command` for the `gh` CLI.
///
/// Always uses the `gh` binary and sets `GH_HOST` to the provided host
/// so authentication targets the correct server. This ensures deterministic
/// host selection even when the parent process has `GH_HOST` set.
///
/// `host` is a portless host identity; the port, if this process has learned
/// one for it, is reattached via [`gh_endpoint`] so `gh` can reach a GHES
/// instance served off 443.
pub(crate) fn gh_cli_command(host: &str) -> Command {
    let mut cmd = Command::new("gh");
    cmd.env("GH_HOST", gh_endpoint(host));
    cmd
}

/// Reachable `gh` endpoints (`host:port`) learned this process, keyed by the
/// lowercased portless host identity.
///
/// Host identity is portless everywhere — `[github_hosts.*]`, `daemon.repos`,
/// the Minion registry — but `gh` needs the port to reach an instance served
/// off 443. The autonomous paths carry only the identity through dozens of
/// call sites, so rather than widen every one of them, the places that read a
/// remote or URL record its endpoint here and the places that hand a host to
/// `gh` (or to `git clone`) look it up. A port is a property of the instance,
/// not of a repo, so one entry per host is enough.
static GH_ENDPOINTS: std::sync::Mutex<std::collections::BTreeMap<String, String>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Records the endpoint of a git remote URL for later [`gh_endpoint`] lookups.
///
/// Uses [`crate::git::remote_gh_host`]: a remote is authoritative for its own
/// authority, so its port is kept even when a configured `web_url` shares it.
/// A different-host `web_url` alias's port is never recorded, and portless
/// URLs record nothing.
///
/// An API-host URL that spells out the scheme's default port (`:443`) is an
/// explicit statement that the instance is on its default port, so it clears
/// any port learned earlier rather than being ignored like a portless URL.
pub(crate) fn record_gh_endpoint_from_remote(
    url: &str,
    host_registry: &crate::config::HostRegistry,
) {
    record_gh_endpoint_for_url(url, host_registry, false);
}

/// Records the endpoint of an issue or PR *web link* (e.g. a `gru do <url>`
/// argument) for later [`gh_endpoint`] lookups.
///
/// A link on a configured `web_url`'s authority (see
/// [`crate::git::is_web_url_authority`]) is the web UI talking, so it neither
/// records nor clears an API port — even when that `web_url` shares the API
/// hostname and differs only by port.
pub(crate) fn record_gh_endpoint_from_web_url(
    url: &str,
    host_registry: &crate::config::HostRegistry,
) {
    record_gh_endpoint_for_url(url, host_registry, true);
}

fn record_gh_endpoint_for_url(
    url: &str,
    host_registry: &crate::config::HostRegistry,
    web_link: bool,
) {
    let Some(parts) = crate::git::split_github_url(url) else {
        return;
    };
    if web_link && crate::git::is_web_url_authority(&parts, host_registry) {
        return;
    }
    let Some(endpoint) = crate::git::remote_gh_host(url, host_registry) else {
        return;
    };
    let explicit_default = parts.host.eq_ignore_ascii_case(&endpoint)
        && parts
            .port
            .is_some_and(|p| crate::git::is_scheme_default_port(parts.scheme, p));
    if explicit_default {
        let mut map = GH_ENDPOINTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(previous) = map.remove(&endpoint.to_ascii_lowercase()) {
            log::debug!(
                "Cleared learned GitHub endpoint {} for {}: {} names the default port",
                previous,
                endpoint,
                url
            );
        }
        return;
    }
    record_gh_endpoint(&endpoint);
}

/// Records `endpoint` (`host:port`) as the reachable address for its host.
/// A portless value is ignored: it carries nothing the identity doesn't.
fn record_gh_endpoint(endpoint: &str) {
    let host = crate::config::strip_host_port(endpoint);
    if host == endpoint {
        return;
    }
    let key = host.to_ascii_lowercase();
    let mut map = GH_ENDPOINTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(previous) = map.get(&key) {
        if !previous.eq_ignore_ascii_case(endpoint) {
            log::warn!(
                "GitHub host {} seen on two ports ({} and {}); using {}",
                host,
                previous,
                endpoint,
                endpoint
            );
        }
    }
    map.insert(key, endpoint.to_string());
}

/// Environment variable that carries learned endpoints from a parent `gru`
/// process to the `gru` workers it spawns, as a comma-separated list of
/// `host:port` values.
///
/// Workers must not rely on re-learning the port from the URL they are handed:
/// that URL is parsed as a web link, and a web link on a configured
/// `web_url`'s authority is deliberately ignored (see
/// [`record_gh_endpoint_from_web_url`]). Handing the table over explicitly
/// keeps parent and worker on the same endpoint.
pub(crate) const GH_ENDPOINTS_ENV: &str = "GRU_GH_ENDPOINTS";

/// Sets [`GH_ENDPOINTS_ENV`] on a child `gru` command from this process's
/// learned endpoints.
///
/// The table is authoritative: it was seeded from any inherited value at
/// startup and updated since, including entries cleared by an explicit
/// default-port remote. So an empty table *removes* the variable rather than
/// letting a stale inherited value reach the child.
pub(crate) fn forward_gh_endpoints(cmd: &mut std::process::Command) {
    let map = GH_ENDPOINTS.lock().unwrap_or_else(|e| e.into_inner());
    apply_gh_endpoints_env(cmd, &map);
}

fn apply_gh_endpoints_env(
    cmd: &mut std::process::Command,
    map: &std::collections::BTreeMap<String, String>,
) {
    match encode_gh_endpoints(map) {
        Some(value) => cmd.env(GH_ENDPOINTS_ENV, value),
        None => cmd.env_remove(GH_ENDPOINTS_ENV),
    };
}

/// Seeds the endpoint table from [`GH_ENDPOINTS_ENV`], if set. Called once at
/// startup so a spawned worker starts with its parent's endpoints.
pub(crate) fn import_gh_endpoints_from_env() {
    if let Ok(value) = std::env::var(GH_ENDPOINTS_ENV) {
        import_gh_endpoints(&value);
    }
}

fn import_gh_endpoints(value: &str) {
    for endpoint in decode_gh_endpoints(value) {
        record_gh_endpoint(endpoint);
    }
}

fn encode_gh_endpoints(map: &std::collections::BTreeMap<String, String>) -> Option<String> {
    if map.is_empty() {
        return None;
    }
    Some(map.values().cloned().collect::<Vec<_>>().join(","))
}

/// Parses a [`GH_ENDPOINTS_ENV`] value, keeping only well-formed
/// `host:port` entries.
fn decode_gh_endpoints(value: &str) -> impl Iterator<Item = &str> {
    value.split(',').map(str::trim).filter(|e| {
        let host = crate::config::strip_host_port(e);
        !host.is_empty() && host != *e && !host.contains(['/', '@', ':'])
    })
}

/// Returns the reachable address for `host`: `host:port` when a ported
/// endpoint has been recorded for it, otherwise `host` unchanged.
///
/// Use this for values handed to `gh` (`GH_HOST`, `--hostname`) or used to
/// build a clone URL — never for host identity or config lookups.
pub(crate) fn gh_endpoint(host: &str) -> String {
    let map = GH_ENDPOINTS.lock().unwrap_or_else(|e| e.into_inner());
    lookup_gh_endpoint(&map, host)
}

fn lookup_gh_endpoint(map: &std::collections::BTreeMap<String, String>, host: &str) -> String {
    // A value that already carries a port is an endpoint, not an identity.
    if crate::config::strip_host_port(host) != host {
        return host.to_string();
    }
    map.get(&host.to_ascii_lowercase())
        .cloned()
        .unwrap_or_else(|| host.to_string())
}

/// Await `fut` unless `shutdown` fires first (checked before the first poll),
/// in which case `fut` is dropped and an error is returned.
///
/// For `gh` processes built with `kill_on_drop(true)`: if it arrives mid-call
/// the process is killed. To avoid spawning at all after shutdown, pass
/// `async { cmd.output().await }`, not `cmd.output()`: tokio's `output()`
/// spawns the child as soon as it is called, before the future is polled.
async fn unless_shutdown<F: std::future::Future>(
    shutdown: &ShutdownSignal,
    fut: F,
) -> Result<F::Output> {
    tokio::select! {
        biased;
        _ = shutdown.wait() => Err(anyhow!("shutdown requested")),
        out = fut => Ok(out),
    }
}

/// Run `cmd` (with `kill_on_drop`) unless process shutdown is requested
/// first; see [`unless_shutdown`].
pub(crate) async fn output_unless_shutdown(mut cmd: Command) -> Result<Output> {
    cmd.kill_on_drop(true);
    // `output()` spawns synchronously, so defer it into the async block.
    Ok(unless_shutdown(crate::shutdown::global(), async move { cmd.output().await }).await??)
}

/// Run a `gh` CLI command and return its stdout on success.
///
/// This is the standard helper for executing `gh` commands. It handles the
/// common boilerplate of running the command, checking the exit status, and
/// extracting stdout.
///
/// # Arguments
/// * `host` - GitHub hostname (sets `GH_HOST` env var)
/// * `args` - Arguments to pass to `gh` (e.g., `&["pr", "view", "123"]`)
///
/// # Returns
/// The command's stdout as a String on success.
///
/// # Errors
/// Returns an error if the command fails to execute or exits with a non-zero status.
pub(crate) async fn run_gh(host: &str, args: &[&str]) -> Result<String> {
    let args_display = truncated_args_display(args);
    // `output()` spawns synchronously, so defer it into the async block.
    let child = async {
        gh_cli_command(host)
            .args(args)
            .kill_on_drop(true)
            .output()
            .await
    };
    let output = unless_shutdown(
        crate::shutdown::global(),
        tokio::time::timeout(Duration::from_secs(GH_TIMEOUT_SECS), child),
    )
    .await
    .with_context(|| format!("gh {} not run", args_display))?
    .with_context(|| format!("gh {} timed out after {}s", args_display, GH_TIMEOUT_SECS))?
    .with_context(|| format!("Failed to execute: gh {}", args_display))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("gh {} failed: {}", args_display, stderr.trim());
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Join `args` for log/error display, truncating any argument longer than 80
/// bytes (on a char boundary) so bodies and GraphQL queries aren't logged verbatim.
pub(crate) fn truncated_args_display(args: &[&str]) -> String {
    args.iter()
        .map(|a| {
            if a.len() > 80 {
                let mut end = 80;
                while !a.is_char_boundary(end) {
                    end -= 1;
                }
                &a[..end]
            } else {
                a
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Like [`run_gh`] but routed through [`gh_api_with_retry`]: honors the shared
/// rate-limit gate and retries transient failures. For autonomous callers;
/// interactive commands should keep the fail-fast [`run_gh`].
pub(crate) async fn run_gh_with_retry(host: &str, args: &[&str]) -> Result<String> {
    run_gh_with_max_retries(host, args, DEFAULT_MAX_RETRIES).await
}

/// [`run_gh_with_retry`] with an explicit transient-retry budget. Use `0` for
/// non-idempotent mutations: a timeout or 5xx is then reported to the caller,
/// who must re-read state and recompute the action instead of blindly
/// replaying it. (A rate-limit rejection is still retried once; the call was
/// not applied.)
pub(crate) async fn run_gh_with_max_retries(
    host: &str,
    args: &[&str],
    max_retries: u32,
) -> Result<String> {
    let output = gh_api_with_retry(host, args, max_retries).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "gh {} failed: {}",
            truncated_args_display(args),
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Check if an error message indicates a transient failure that should be retried.
///
/// Transient failures include network issues and temporary server errors.
/// Rate limit errors are **excluded** — they are handled separately via
/// [`is_rate_limit_error`] and [`sleep_until_rate_limit_reset`].
pub(crate) fn is_retryable_error(stderr: &str) -> bool {
    // Exclude rate limit errors first — they get separate handling.
    // Pass the original stderr so it is only lowercased once inside
    // is_rate_limit_error, avoiding a redundant allocation here.
    if is_rate_limit_error(stderr) {
        return false;
    }

    // All patterns must be lowercase for case-insensitive matching
    let retryable_patterns = [
        // HTTP status codes
        "502",
        "503",
        "504",
        // Network errors
        "timeout",
        "timed out",
        "connection reset",
        "connection refused",
        "network unreachable",
        "network error",
        "etimedout",
        "econnreset",
        "econnrefused",
        // DNS errors
        "resolve host",
        "name resolution",
        // Server errors
        "internal server error",
        "service unavailable",
        "bad gateway",
        "gateway timeout",
        // Generic transient
        "temporary",
        "try again",
    ];

    let lower_stderr = stderr.to_lowercase();
    retryable_patterns
        .iter()
        .any(|pattern| lower_stderr.contains(pattern))
}

/// Calculate retry delay with exponential backoff capped at MAX_DELAY_SECS.
///
/// Uses `BASE_DELAY_SECS^attempt` formula, capped at `MAX_DELAY_SECS`.
/// Attempt numbers are 1-indexed (first retry = attempt 1).
fn calculate_retry_delay(attempt: u32) -> u64 {
    std::cmp::min(BASE_DELAY_SECS.saturating_pow(attempt), MAX_DELAY_SECS)
}

/// Execute a gh API command with retry logic and exponential backoff.
///
/// Rate limit errors are handled separately: instead of exponential backoff,
/// the function sleeps until the GitHub rate limit reset window and retries once.
/// Transient errors use exponential backoff up to `max_retries` times.
///
/// Returns the raw [`Output`] regardless of exit status — both successful
/// responses and non-retryable failures are returned as `Ok(Output)`.
/// Callers **must** check `output.status.success()` to distinguish the two.
///
/// Once process shutdown has been requested ([`crate::shutdown`]), no new
/// request is started, an in-flight `gh` call is killed (both return `Err`),
/// and pending retries are skipped.
///
/// # Arguments
/// * `host` - GitHub hostname (e.g., "github.com" or "ghe.example.com")
/// * `args` - The arguments to pass to the gh command
/// * `max_retries` - Maximum number of retry attempts for transient errors
pub(crate) async fn gh_api_with_retry(
    host: &str,
    args: &[&str],
    max_retries: u32,
) -> Result<Output> {
    let args_str = truncated_args_display(args);
    let mut env = GhRetryEnv { host, args };
    retry_gh_call(&mut env, &args_str, max_retries).await
}

/// Like [`gh_api_with_retry`] but returns a rate-limited response immediately
/// instead of sleeping until the reset window. Transient-error retries still
/// apply. For callers (e.g. the lab wake scan) that must not stall on an
/// exhausted quota and can back off or fall back themselves.
pub(crate) async fn gh_api_return_on_rate_limit(
    host: &str,
    args: &[&str],
    max_retries: u32,
) -> Result<Output> {
    let args_str = truncated_args_display(args);
    let mut env = GhRetryEnv { host, args };
    retry_gh_call_with(
        &mut env,
        &args_str,
        max_retries,
        RateLimitPolicy::ReturnImmediately,
    )
    .await
}

/// What to do when a call is rate limited.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RateLimitPolicy {
    /// Sleep until the reset window and retry once.
    WaitAndRetry,
    /// Return the failing output right away.
    ReturnImmediately,
}

/// The side effects of [`gh_api_with_retry`], behind a trait so tests can
/// script `gh` results and shutdown timing without spawning processes.
trait RetryEnv {
    /// Wait out a rate limit signalled by a peer Minion.
    async fn wait_shared_rate_limit(&mut self) -> SleepOutcome;
    /// Run the `gh` command once.
    async fn run(&mut self) -> Result<Output>;
    /// Sleep until the rate-limit window resets.
    async fn sleep_rate_limit(&mut self) -> SleepOutcome;
    /// Sleep for a transient-error backoff.
    async fn sleep_backoff(&mut self, delay: Duration) -> SleepOutcome;
    /// Called after a successful call.
    fn on_success(&mut self);
}

struct GhRetryEnv<'a> {
    host: &'a str,
    args: &'a [&'a str],
}

impl RetryEnv for GhRetryEnv<'_> {
    async fn wait_shared_rate_limit(&mut self) -> SleepOutcome {
        // The shared file only ever carries a core reset (see
        // `apply_rate_limit_lookup`), so GraphQL calls, which use their own
        // quota, skip the gate. Still honor shutdown.
        if gh_call_kind(self.args) == GhCallKind::Graphql {
            return if crate::shutdown::global().is_triggered() {
                SleepOutcome::Cancelled
            } else {
                SleepOutcome::Elapsed
            };
        }
        crate::shared_rate_limit::wait_if_shared_rate_limited(self.host).await
    }

    async fn run(&mut self) -> Result<Output> {
        // Race the call against shutdown so a hung `gh` doesn't hold up the
        // first Ctrl-C; kill_on_drop stops it when shutdown wins.
        // `output()` spawns synchronously, so defer it into the async block.
        let call = async {
            gh_cli_command(self.host)
                .args(self.args)
                .kill_on_drop(true)
                .output()
                .await
        };
        let display = truncated_args_display(self.args);
        // `--paginate` runs many requests under one process; give it a longer
        // budget so a large but healthy listing isn't timed out every attempt.
        let secs = if self.args.contains(&"--paginate") {
            GH_PAGINATE_TIMEOUT_SECS
        } else {
            GH_TIMEOUT_SECS
        };
        let timed = tokio::time::timeout(Duration::from_secs(secs), call);
        match unless_shutdown(crate::shutdown::global(), timed)
            .await
            .with_context(|| format!("gh {} not run", display))?
        {
            Ok(res) => res.with_context(|| format!("Failed to execute: gh {}", display)),
            // Per-attempt timeout: surface as a retryable transient failure.
            Err(_) => {
                log::warn!("gh {} timed out after {}s", display, secs);
                Ok(timeout_output(secs))
            }
        }
    }

    async fn sleep_rate_limit(&mut self) -> SleepOutcome {
        sleep_until_rate_limit_reset(self.host, gh_call_kind(self.args)).await
    }

    async fn sleep_backoff(&mut self, delay: Duration) -> SleepOutcome {
        crate::shutdown::global().sleep(delay).await
    }

    fn on_success(&mut self) {
        // Clear any shared rate-limit signal only when a REST call succeeds:
        // that proves the core window has passed. GraphQL calls and other
        // `gh` subcommands (e.g. `gh pr view`, mostly GraphQL-backed) say
        // nothing about core, so leave an active core signal in place; it
        // expires on its own at the reset epoch.
        if gh_call_kind(self.args) == GhCallKind::Rest {
            crate::shared_rate_limit::clear_rate_limit(self.host);
        }
    }
}

/// Synthetic failed `Output` for a per-attempt timeout. The stderr text matches
/// [`is_retryable_error`] so the retry loop treats it as transient.
fn timeout_output(secs: u64) -> Output {
    #[cfg(unix)]
    let status = {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(1 << 8)
    };
    #[cfg(windows)]
    let status = {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(1)
    };
    Output {
        status,
        stdout: Vec::new(),
        // No command arguments here: stderr is pattern-matched by the retry
        // classifier, and args (e.g. a PR number like 429) could match it.
        stderr: format!("gh timed out after {secs}s").into_bytes(),
    }
}

/// The retry loop behind [`gh_api_with_retry`].
async fn retry_gh_call(
    env: &mut impl RetryEnv,
    args_str: &str,
    max_retries: u32,
) -> Result<Output> {
    retry_gh_call_with(env, args_str, max_retries, RateLimitPolicy::WaitAndRetry).await
}

async fn retry_gh_call_with(
    env: &mut impl RetryEnv,
    args_str: &str,
    max_retries: u32,
    policy: RateLimitPolicy,
) -> Result<Output> {
    let mut attempts = 0;
    let mut rate_limit_retried = false;

    loop {
        // If another Minion has signalled a rate limit for this host, wait
        // for the reset window before spawning `gh`. Avoids the N×62s waste
        // of every Minion independently discovering the same limit.
        // `Cancelled` here means shutdown has been requested, whether or not a
        // shared window was active (see `wait_if_shared_rate_limited`), so no
        // new request is started.
        if env.wait_shared_rate_limit().await == SleepOutcome::Cancelled {
            anyhow::bail!("Shutdown requested; skipped: gh {}", args_str);
        }

        let output = env.run().await?;

        if output.status.success() {
            if attempts > 0 || rate_limit_retried {
                log::info!("GitHub API call succeeded after retries: gh {}", args_str);
            }
            env.on_success();
            return Ok(output);
        }

        let stderr = String::from_utf8_lossy(&output.stderr);

        // Rate limit errors: sleep until reset, retry once
        if is_rate_limit_error(&stderr) {
            if rate_limit_retried || policy == RateLimitPolicy::ReturnImmediately {
                return Ok(output);
            }
            rate_limit_retried = true;
            if env.sleep_rate_limit().await == SleepOutcome::Cancelled {
                log::info!(
                    "Shutdown requested during rate-limit wait; not retrying: gh {}",
                    args_str
                );
                return Ok(output);
            }
            continue;
        }

        // Transient errors: exponential backoff
        if attempts < max_retries && is_retryable_error(&stderr) {
            attempts += 1;
            let delay_secs = calculate_retry_delay(attempts);
            let delay = Duration::from_secs(delay_secs);
            log::warn!(
                "GitHub API call failed (retry {}/{}): {}. Waiting {:?}...",
                attempts,
                max_retries,
                stderr.trim(),
                delay
            );
            if env.sleep_backoff(delay).await == SleepOutcome::Cancelled {
                log::info!(
                    "Shutdown requested during retry backoff; not retrying: gh {}",
                    args_str
                );
                return Ok(output);
            }
        } else {
            // Either not retryable or max retries exceeded — return output for caller to handle
            return Ok(output);
        }
    }
}

/// Queries the GitHub API for the repository's default branch.
///
/// Uses `gh api repos/OWNER/REPO --jq .default_branch`.
pub(crate) async fn get_default_branch(host: &str, owner: &str, repo: &str) -> Result<String> {
    let endpoint = format!("repos/{}", repo_slug(owner, repo));
    let stdout = run_gh(host, &["api", &endpoint, "--jq", ".default_branch"]).await?;
    let branch = stdout.trim().to_string();
    if branch.is_empty() {
        anyhow::bail!(
            "GitHub API returned an empty default_branch for {}/{}",
            owner,
            repo
        );
    }
    Ok(branch)
}

// ============================================================================
// Rate Limit Handling
// ============================================================================

/// Default fallback sleep duration (seconds) when the rate limit reset time
/// cannot be determined (e.g., `gh api rate_limit` itself is rate-limited).
const RATE_LIMIT_FALLBACK_SLEEP_SECS: u64 = 60;

/// Small jitter added after the reset timestamp to avoid thundering herd.
const RATE_LIMIT_JITTER_SECS: u64 = 5;

/// Check if a `gh` CLI error indicates a GitHub rate limit (as opposed to a
/// transient server error).  Rate limit errors are never worth retrying with
/// exponential backoff — the caller should sleep until the reset window.
pub(crate) fn is_rate_limit_error(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    lower.contains("rate limit")
        || lower.contains("rate-limit")
        || lower.contains("too many requests")
        || contains_standalone_429(&lower)
}

/// Return true if the string contains "429" that is not part of a larger
/// number (i.e., not immediately preceded or followed by a digit). This
/// avoids matching timestamps or request IDs that happen to contain "429".
fn contains_standalone_429(s: &str) -> bool {
    let bytes = s.as_bytes();
    let len = bytes.len();
    if len < 3 {
        return false;
    }
    for i in 0..=len - 3 {
        if &bytes[i..i + 3] == b"429" {
            let prev_is_digit = i > 0 && bytes[i - 1].is_ascii_digit();
            let next_is_digit = i + 3 < len && bytes[i + 3].is_ascii_digit();
            if !prev_is_digit && !next_is_digit {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct RateLimitRate {
    remaining: u64,
    reset: u64,
}

#[derive(Debug, Default, Deserialize)]
struct RateLimitResources {
    core: Option<RateLimitRate>,
    graphql: Option<RateLimitRate>,
}

/// Subset of the `gh api rate_limit` response. `resources.core` and the
/// top-level `rate` describe the same REST bucket; `resources.graphql` is a
/// separate quota used by many `gh pr` / `gh issue` subcommands.
#[derive(Debug, Deserialize)]
struct RateLimitResponse {
    #[serde(default)]
    resources: RateLimitResources,
    rate: Option<RateLimitRate>,
}

/// A GitHub quota bucket that rate-limit handling knows about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RateLimitBucket {
    Core,
    Graphql,
}

impl RateLimitBucket {
    fn as_str(self) -> &'static str {
        match self {
            RateLimitBucket::Core => "core",
            RateLimitBucket::Graphql => "graphql",
        }
    }
}

/// Which API a rate-limited `gh` call went through, used to pick the
/// matching quota bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GhCallKind {
    /// `gh api <path>` — REST, counts against `core`.
    Rest,
    /// `gh api graphql` — counts against `graphql`.
    Graphql,
    /// Anything else (e.g. `gh pr ...`), which may use either API.
    Unknown,
}

/// Classify `gh` arguments by the API they hit.
fn gh_call_kind(args: &[&str]) -> GhCallKind {
    match args {
        ["api", "graphql", ..] => GhCallKind::Graphql,
        ["api", ..] => GhCallKind::Rest,
        _ => GhCallKind::Unknown,
    }
}

/// Info extracted from the GitHub rate limit API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RateLimitInfo {
    /// Which quota bucket this info describes.
    bucket: RateLimitBucket,
    /// Remaining requests in the current window.
    remaining: u64,
    /// Unix epoch when the current window resets.
    reset: u64,
}

impl RateLimitResponse {
    fn bucket(&self, bucket: RateLimitBucket) -> Option<RateLimitInfo> {
        let rate = match bucket {
            RateLimitBucket::Core => self.resources.core.or(self.rate),
            RateLimitBucket::Graphql => self.resources.graphql,
        }?;
        Some(RateLimitInfo {
            bucket,
            remaining: rate.remaining,
            reset: rate.reset,
        })
    }

    /// One-line summary of both buckets for log messages.
    fn describe(&self) -> String {
        [RateLimitBucket::Core, RateLimitBucket::Graphql]
            .into_iter()
            .map(|b| match self.bucket(b) {
                Some(i) => format!("{} remaining={} reset={}", b.as_str(), i.remaining, i.reset),
                None => format!("{} unavailable", b.as_str()),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Pick the quota bucket most likely responsible for a rate-limit error.
///
/// When the call kind is known, use the matching bucket: a REST call that
/// hits a limit while core still has quota is a secondary limit, even if
/// GraphQL happens to be exhausted.
///
/// For [`GhCallKind::Unknown`]:
/// - among exhausted buckets (`remaining == 0`) whose reset is in the future
///   and within the stale threshold (implausible resets are skipped so they
///   can't hide a usable one), use the one with the *latest* reset. `retry_gh_call` retries
///   only once after a rate-limit sleep, so waking at the earlier reset
///   could make that single retry fail if the call hit the other bucket.
///   The cost is oversleeping by at most one window (~1h) for the other.
/// - otherwise, any exhausted bucket (its reset is past, which the caller
///   treats as a short fallback);
/// - otherwise core, whose `remaining > 0` signals a secondary
///   (concurrency) limit to the caller.
///
/// Only the local sleep uses a GraphQL pick; the shared peer signal is
/// written for core resets only (see [`apply_rate_limit_lookup`]).
fn select_rate_limit_bucket(
    resp: &RateLimitResponse,
    now: u64,
    kind: GhCallKind,
) -> Option<RateLimitInfo> {
    let core = resp.bucket(RateLimitBucket::Core);
    let graphql = resp.bucket(RateLimitBucket::Graphql);
    match kind {
        GhCallKind::Rest => return core,
        GhCallKind::Graphql => return graphql,
        GhCallKind::Unknown => {}
    }
    let exhausted = || {
        [core, graphql]
            .into_iter()
            .flatten()
            .filter(|b| b.remaining == 0)
    };

    exhausted()
        .filter(|b| {
            b.reset > now && b.reset - now <= crate::shared_rate_limit::STALE_THRESHOLD_SECS
        })
        .max_by_key(|b| b.reset)
        .or_else(|| exhausted().next())
        .or(core)
        .or(graphql)
}

/// Result of a successful `gh api rate_limit` lookup.
#[derive(Debug)]
struct RateLimitLookup {
    /// Bucket chosen by [`select_rate_limit_bucket`].
    info: RateLimitInfo,
    /// Wall-clock epoch used for the choice.
    now: u64,
    /// Summary of all buckets, for logs.
    summary: String,
    /// The core bucket, kept separately from `info` so its reset can be
    /// shared with peers even when another bucket drives the local sleep.
    core: Option<RateLimitInfo>,
}

/// The core reset to publish to peers, if core is exhausted and its reset is
/// one we would sleep until ourselves (future and within the stale bound).
fn core_peer_reset(core: Option<RateLimitInfo>, now: u64) -> Option<u64> {
    let core = core?;
    match rate_limit_sleep_plan(core.remaining, core.reset, now) {
        RateLimitSleep::UntilReset { reset, .. } => Some(reset),
        _ => None,
    }
}

/// Query the GitHub rate limit API and pick the bucket matching `kind`.
///
/// Returns `None` if the API call fails (chicken-and-egg: we may already be
/// rate-limited), times out, the response cannot be parsed, or it lacks the
/// needed bucket.
async fn get_rate_limit_reset(host: &str, kind: GhCallKind) -> Option<RateLimitLookup> {
    let child = gh_cli_command(host)
        .args(["api", "rate_limit"])
        .kill_on_drop(true)
        .output();

    let output = tokio::time::timeout(Duration::from_secs(GH_TIMEOUT_SECS), child)
        .await
        .ok()? // timeout elapsed
        .ok()?; // spawn/IO error

    if !output.status.success() {
        return None;
    }

    let body = String::from_utf8_lossy(&output.stdout);
    let parsed: RateLimitResponse = serde_json::from_str(&body).ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let info = select_rate_limit_bucket(&parsed, now, kind)?;
    Some(RateLimitLookup {
        info,
        now,
        summary: parsed.describe(),
        core: parsed.bucket(RateLimitBucket::Core),
    })
}

/// How long to sleep after a rate-limit error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RateLimitSleep {
    /// Quota is exhausted and the reset epoch is in the future: sleep
    /// `sleep_secs` (time to reset plus jitter).
    UntilReset { sleep_secs: u64, reset: u64 },
    /// Quota still has requests left: likely a secondary (concurrency) limit.
    SecondaryFallback,
    /// Quota is exhausted but the reset epoch is not in the future (stale
    /// data or clock skew).
    ResetPastFallback,
    /// Reset epoch is implausibly far away (beyond the shared-file stale
    /// threshold; GitHub windows are ~1h). Likely clock skew or bad data.
    ResetTooFarFallback,
}

/// Decide how long to sleep given the quota state. Pure so it can be tested.
///
/// When `remaining == 0` the reset epoch is trustworthy — the quota will not
/// come back before then — so we sleep until `reset + jitter` regardless of
/// how far away it is, up to a sanity bound matching the shared-file stale
/// threshold. Retrying earlier only produces more rejected requests.
fn rate_limit_sleep_plan(remaining: u64, reset: u64, now: u64) -> RateLimitSleep {
    if remaining > 0 {
        return RateLimitSleep::SecondaryFallback;
    }
    match reset.checked_sub(now) {
        Some(0) | None => RateLimitSleep::ResetPastFallback,
        Some(diff) if diff > crate::shared_rate_limit::STALE_THRESHOLD_SECS => {
            RateLimitSleep::ResetTooFarFallback
        }
        Some(diff) => RateLimitSleep::UntilReset {
            sleep_secs: diff.saturating_add(RATE_LIMIT_JITTER_SECS),
            reset,
        },
    }
}

/// Handle a rate limit error on a `gh` call of the given kind by sleeping
/// until the reset window.
///
/// 1. Queries `gh api rate_limit` and picks the core or GraphQL bucket
///    (see [`select_rate_limit_bucket`]).
/// 2. If that bucket is exhausted and its reset is in the future, sleeps
///    until `reset + jitter`. For the core bucket it also writes `reset` to
///    the shared rate-limit file so peer Minions wait as well.
/// 3. Otherwise (quota remaining, i.e. a secondary limit; reset already
///    past or implausibly far; or the rate limit API itself fails) sleeps a
///    fixed [`RATE_LIMIT_FALLBACK_SLEEP_SECS`].
///
/// The sleep races against the process-wide shutdown signal
/// ([`crate::shutdown::global`]); returns [`SleepOutcome::Cancelled`] if
/// shutdown was requested so the caller can skip the retry.
async fn sleep_until_rate_limit_reset(host: &str, kind: GhCallKind) -> SleepOutcome {
    sleep_until_rate_limit_reset_with(host, kind, crate::shutdown::global()).await
}

/// [`sleep_until_rate_limit_reset`] with an explicit shutdown signal, so tests
/// can use a local signal instead of the process-wide one.
async fn sleep_until_rate_limit_reset_with(
    host: &str,
    kind: GhCallKind,
    shutdown: &ShutdownSignal,
) -> SleepOutcome {
    // Race the reset lookup against shutdown too: `gh api rate_limit` can take
    // up to GH_TIMEOUT_SECS. `biased` polls shutdown first, so an
    // already-triggered signal returns before `gh` is spawned; if shutdown
    // wins later, dropping the lookup kills `gh` (kill_on_drop).
    let lookup = tokio::select! {
        biased;
        _ = shutdown.wait() => return SleepOutcome::Cancelled,
        lookup = get_rate_limit_reset(host, kind) => lookup,
    };
    apply_rate_limit_lookup(host, lookup, shutdown).await
}

/// Sleep (and signal peers) according to a rate-limit lookup. Split out from
/// [`sleep_until_rate_limit_reset_with`] so tests can skip the `gh` call.
async fn apply_rate_limit_lookup(
    host: &str,
    lookup: Option<RateLimitLookup>,
    shutdown: &ShutdownSignal,
) -> SleepOutcome {
    let Some(RateLimitLookup {
        info,
        now,
        summary,
        core,
    }) = lookup
    else {
        log::warn!(
            "Rate limited (could not query reset time). Sleeping {}s as fallback.",
            RATE_LIMIT_FALLBACK_SLEEP_SECS,
        );
        return shutdown
            .sleep(Duration::from_secs(RATE_LIMIT_FALLBACK_SLEEP_SECS))
            .await;
    };
    let bucket = info.bucket.as_str();

    // Signal peer Minions so they skip their own doomed calls. Only the core
    // reset is shared: the file is per host and gates every non-GraphQL peer
    // call, so a GraphQL reset would stall REST calls that would succeed.
    // Publish it whenever core is exhausted, even if GraphQL (or a secondary
    // limit) drives the local sleep.
    if let Some(reset) = core_peer_reset(core, now) {
        crate::shared_rate_limit::write_rate_limit_until(host, reset);
    }

    match rate_limit_sleep_plan(info.remaining, info.reset, now) {
        RateLimitSleep::UntilReset { sleep_secs, reset } => {
            let reset_time = chrono::DateTime::from_timestamp(reset as i64, 0)
                .map(|dt| {
                    dt.with_timezone(&chrono::Local)
                        .format("%l:%M %p")
                        .to_string()
                })
                .unwrap_or_else(|| "unknown".to_string());
            log::warn!(
                "Rate limited ({} remaining=0). Pausing until {} ({}m {}s)",
                bucket,
                reset_time.trim(),
                sleep_secs / 60,
                sleep_secs % 60,
            );
            return shutdown.sleep(Duration::from_secs(sleep_secs)).await;
        }
        RateLimitSleep::SecondaryFallback => {
            log::warn!(
                "Rate limited but {} quota has {} remaining (secondary/concurrency limit; {}). \
                 Sleeping {}s as fallback.",
                bucket,
                info.remaining,
                summary,
                RATE_LIMIT_FALLBACK_SLEEP_SECS,
            );
        }
        RateLimitSleep::ResetTooFarFallback => {
            log::warn!(
                "Rate limited but {} reset epoch {} is implausibly far away (now={}; {}). \
                 Sleeping {}s as fallback.",
                bucket,
                info.reset,
                now,
                summary,
                RATE_LIMIT_FALLBACK_SLEEP_SECS,
            );
        }
        RateLimitSleep::ResetPastFallback => {
            log::warn!(
                "Rate limited but {} reset epoch {} is already past (now={}; {}). \
                 Sleeping {}s as fallback.",
                bucket,
                info.reset,
                now,
                summary,
                RATE_LIMIT_FALLBACK_SLEEP_SECS,
            );
        }
    }

    shutdown
        .sleep(Duration::from_secs(RATE_LIMIT_FALLBACK_SLEEP_SECS))
        .await
}

/// Build a full GitHub issue URL for a repo in "owner/repo" format, with an explicit host.
///
/// Returns `Some(url)` when `repo` is a valid `owner/repo` string, otherwise `None`.
pub(crate) fn build_issue_url_with_host(
    repo: &str,
    host: &str,
    issue_number: u64,
) -> Option<String> {
    let (owner, repo_name) = repo.split_once('/')?;
    if owner.is_empty() || repo_name.is_empty() || repo_name.contains('/') {
        return None;
    }
    Some(format!(
        "https://{}/{}/{}/issues/{}",
        host, owner, repo_name, issue_number
    ))
}

// ============================================================================
// gh CLI Helper Functions
// ============================================================================
// These functions use the gh CLI directly for all GitHub API operations.

/// Mark a draft PR as ready for review using gh CLI
///
/// # Arguments
/// * `owner` - Repository owner
/// * `repo` - Repository name
/// * `pr_number` - PR number
pub(crate) async fn mark_pr_ready_via_cli(
    owner: &str,
    repo: &str,
    host: &str,
    pr_number: &str,
) -> Result<()> {
    let repo_full = repo_slug(owner, repo);
    run_gh(host, &["pr", "ready", pr_number, "--repo", &repo_full]).await?;
    Ok(())
}

/// List issues with a label, excluding blocked and already-claimed issues, using gh CLI search.
///
/// Uses GitHub's search qualifiers to exclude:
/// - Issues in GitHub's native blocked state (`-is:blocked`)
/// - Issues labeled `gru:blocked` or `gru:waiting`
/// - Issues already claimed (`gru:in-progress`)
///
/// # Arguments
/// * `owner` - Repository owner
/// * `repo` - Repository name
/// * `label` - Label to search for (e.g., "gru:todo")
///
/// # Returns
/// List of `CandidateIssue` values (number + optional body) matching the criteria (capped at 100)
/// Build a GitHub search query that finds issues with the given label while excluding
/// blocked and in-progress issues. Escapes special characters in the label.
fn build_ready_issues_search_query(label: &str) -> String {
    let escaped_label = label.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "label:\"{}\" -is:blocked -label:\"{}\" -label:\"{}\" -label:\"{}\"",
        escaped_label,
        labels::BLOCKED,
        labels::WAITING,
        labels::IN_PROGRESS,
    )
}

pub(crate) async fn list_ready_issues_via_cli(
    owner: &str,
    repo: &str,
    host: &str,
    label: &str,
) -> Result<Vec<CandidateIssue>> {
    let repo_full = repo_slug(owner, repo);
    let search_query = build_ready_issues_search_query(label);
    let stdout = run_gh(
        host,
        &[
            "issue",
            "list",
            "--repo",
            &repo_full,
            "--search",
            &search_query,
            "--state",
            "open",
            "--json",
            "number,body,labels",
            "--limit",
            "100",
        ],
    )
    .await?;

    let items: Vec<CandidateIssue> =
        serde_json::from_str(&stdout).context("Failed to parse gh issue list JSON output")?;

    Ok(items)
}

/// An in-progress issue returned by the recovery scan query.
#[derive(Debug)]
pub(crate) struct InProgressIssue {
    pub(crate) number: u64,
    /// When the issue was last updated (proxy for when it was claimed).
    pub(crate) updated_at: chrono::DateTime<chrono::Utc>,
}

/// Parse the JSON output of `gh issue list --json number,updatedAt` into
/// `InProgressIssue` values.
///
/// Exposed for unit testing. Returns an error if the JSON is malformed.
/// Logs a warning when the result count equals `limit` (possible truncation).
pub(crate) fn parse_in_progress_issues(
    json: &str,
    owner: &str,
    repo: &str,
    limit: usize,
) -> Result<Vec<InProgressIssue>> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct IssueRow {
        number: u64,
        updated_at: chrono::DateTime<chrono::Utc>,
    }

    let items: Vec<IssueRow> = serde_json::from_str(json)
        .context("Failed to parse gh issue list (in-progress) JSON output")?;

    if items.len() == limit {
        log::warn!(
            "⚠️  Recovery scan: gh issue list returned exactly {} results for {}/{} — \
             some in-progress issues may have been truncated",
            limit,
            owner,
            repo
        );
    }

    Ok(items
        .into_iter()
        .map(|i| InProgressIssue {
            number: i.number,
            updated_at: i.updated_at,
        })
        .collect())
}

/// List open issues with the `gru:in-progress` label using gh CLI.
///
/// Returns issue numbers and their `updatedAt` timestamps so callers can filter
/// by how long the issue has been in-progress. Used by the lab recovery scan.
pub(crate) async fn list_in_progress_issues_via_cli(
    host: &str,
    owner: &str,
    repo: &str,
) -> Result<Vec<InProgressIssue>> {
    const LIMIT: usize = 100;
    let repo_full = repo_slug(owner, repo);
    let limit_str = LIMIT.to_string();
    let stdout = run_gh(
        host,
        &[
            "issue",
            "list",
            "--repo",
            &repo_full,
            "--label",
            labels::IN_PROGRESS,
            "--state",
            "open",
            "--json",
            "number,updatedAt",
            "--limit",
            &limit_str,
        ],
    )
    .await?;

    parse_in_progress_issues(&stdout, owner, repo, LIMIT)
}

/// Issue candidate returned by list queries, with optional body for dependency checking
#[derive(Debug, Clone, serde::Deserialize)]
pub(crate) struct CandidateIssue {
    pub(crate) number: u64,
    #[serde(default)]
    pub(crate) body: Option<String>,
    #[serde(default)]
    pub(crate) labels: Vec<IssueLabel>,
}

/// Returns a sort key for priority labels on a candidate issue.
///
/// Lower values are higher priority:
///   0 = critical, 1 = high, 2 = medium, 3 = unlabeled, 4 = low
pub(crate) fn priority_sort_key(labels: &[IssueLabel]) -> u8 {
    labels
        .iter()
        .filter_map(|l| match l.name.as_str() {
            "priority:critical" => Some(0u8),
            "priority:high" => Some(1),
            "priority:medium" => Some(2),
            "priority:low" => Some(4),
            _ => None,
        })
        .min()
        .unwrap_or(3) // unlabeled = neutral, between medium and low
}

/// Fetch issue details using gh CLI
///
/// # Arguments
/// * `owner` - Repository owner (user or organization)
/// * `repo` - Repository name
/// * `number` - Issue number
pub(crate) async fn get_issue_via_cli(
    owner: &str,
    repo: &str,
    host: &str,
    number: u64,
) -> Result<IssueInfo> {
    let repo_full = repo_slug(owner, repo);
    let number_str = number.to_string();
    let stdout = run_gh(
        host,
        &[
            "issue",
            "view",
            &number_str,
            "--repo",
            &repo_full,
            "--json",
            "title,body,labels",
        ],
    )
    .await?;

    let issue: IssueInfo =
        serde_json::from_str(&stdout).context("Failed to parse gh issue view JSON output")?;

    Ok(issue)
}

/// Quick revalidation check for an issue before dispatch.
///
/// Fetches the issue's current state and labels in a single API call to detect
/// TOCTOU races (issue closed or claimed between poll and dispatch).
///
/// Returns `true` if the issue is still eligible: the issue is still open and
/// does not have any ineligible label such as `gru:in-progress`, `gru:done`,
/// or `gru:failed`.
/// Returns `true` (fail-open) if the API call or response parsing fails, so that
/// transient errors don't block dispatch.
pub async fn is_issue_still_eligible(owner: &str, repo: &str, host: &str, number: u64) -> bool {
    #[derive(serde::Deserialize)]
    struct RevalidationInfo {
        state: String,
        #[serde(default)]
        labels: Vec<IssueLabel>,
    }

    let repo_full = repo_slug(owner, repo);
    let number_str = number.to_string();
    let result = run_gh(
        host,
        &[
            "issue",
            "view",
            &number_str,
            "--repo",
            &repo_full,
            "--json",
            "state,labels",
        ],
    )
    .await;

    match result {
        Ok(stdout) => match serde_json::from_str::<RevalidationInfo>(&stdout) {
            Ok(info) => {
                let eligible = check_issue_eligibility(&info.state, &info.labels);
                if !eligible.0 {
                    log::info!(
                        "⏭️  Issue #{} {}, skipping",
                        number,
                        eligible.1.unwrap_or_default()
                    );
                }
                eligible.0
            }
            Err(e) => {
                log::warn!(
                    "⚠️  Failed to parse revalidation response for issue #{}: {} — proceeding anyway",
                    number,
                    e
                );
                true // fail-open
            }
        },
        Err(e) => {
            log::warn!(
                "⚠️  Revalidation API call failed for issue #{}: {} — proceeding anyway",
                number,
                e
            );
            true // fail-open
        }
    }
}

/// Pure decision logic for issue eligibility based on state and labels.
///
/// Returns `(true, None)` if eligible, or `(false, Some(reason))` if not.
pub(crate) fn check_issue_eligibility(
    state: &str,
    labels: &[IssueLabel],
) -> (bool, Option<String>) {
    if state != "OPEN" {
        return (false, Some(format!("is no longer open (state: {})", state)));
    }
    if let Some(label) = labels.iter().find(|l| {
        l.name == crate::labels::IN_PROGRESS || crate::labels::NO_RETRY.contains(&l.name.as_str())
    }) {
        return (
            false,
            Some(format!(
                "has ineligible label ({}) since last poll",
                label.name
            )),
        );
    }
    (true, None)
}

/// Check if a GitHub issue is closed.
///
/// Returns `true` if the issue state is `"closed"` (the REST API value).
pub async fn is_issue_closed_via_cli(
    owner: &str,
    repo: &str,
    host: &str,
    number: u64,
) -> Result<bool> {
    let endpoint = format!("repos/{owner}/{repo}/issues/{number}");
    let stdout = run_gh(
        host,
        &["api", &endpoint, "--cache", "300s", "--jq", ".state"],
    )
    .await?;

    let state = stdout.trim().to_string();
    if state.is_empty() {
        return Err(anyhow!(
            "gh api returned empty state for issue #{} in {}/{}",
            number,
            owner,
            repo
        ));
    }
    Ok(state == "closed")
}

/// Check whether a PR is still open (i.e., not merged or closed).
///
/// Returns `true` if the PR state is `"open"` (the REST API value), `false` otherwise.
///
/// # Arguments
/// * `owner` - Repository owner (user or organization)
/// * `repo` - Repository name
/// * `host` - GitHub hostname
/// * `number` - PR number
pub async fn is_pr_open_via_cli(owner: &str, repo: &str, host: &str, number: u64) -> Result<bool> {
    let endpoint = format!("repos/{owner}/{repo}/pulls/{number}");
    let stdout = run_gh(
        host,
        &["api", &endpoint, "--cache", "300s", "--jq", ".state"],
    )
    .await?;

    let state = stdout.trim().to_string();
    if state.is_empty() {
        return Err(anyhow!(
            "gh api returned empty state for PR #{} in {}/{}",
            number,
            owner,
            repo
        ));
    }
    Ok(state == "open")
}

/// Check whether a PR has been merged.
///
/// Returns `true` if the PR state is "MERGED", `false` otherwise.
pub async fn is_pr_merged_via_cli(
    owner: &str,
    repo: &str,
    host: &str,
    number: u64,
) -> Result<bool> {
    let repo_full = repo_slug(owner, repo);
    let number_str = number.to_string();
    let stdout = run_gh(
        host,
        &[
            "pr",
            "view",
            &number_str,
            "--repo",
            &repo_full,
            "--json",
            "state",
            "--jq",
            ".state",
        ],
    )
    .await?;

    let state = stdout.trim().to_string();
    if state.is_empty() {
        return Err(anyhow!(
            "gh pr view returned empty state for PR #{} in {}/{}",
            number,
            owner,
            repo
        ));
    }
    Ok(state == "MERGED")
}

/// A PR's merge.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Merge {
    pub(crate) at: chrono::DateTime<chrono::Utc>,
    /// The PR's branch.
    pub(crate) branch: String,
}

/// When and from which branch a PR was merged, or `None` if it hasn't been.
pub(crate) async fn pr_merge(
    owner: &str,
    repo: &str,
    host: &str,
    number: u64,
) -> Result<Option<Merge>> {
    let repo_full = repo_slug(owner, repo);
    let number = number.to_string();
    let args = [
        "pr",
        "view",
        &number,
        "--repo",
        &repo_full,
        "--json",
        "mergedAt,headRefName",
    ];
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply {
        merged_at: Option<chrono::DateTime<chrono::Utc>>,
        head_ref_name: String,
    }
    let reply: Reply = serde_json::from_str(&run_gh(host, &args).await?)
        .with_context(|| format!("Unexpected reply about PR #{number} in {repo_full}"))?;
    Ok(reply.merged_at.map(|at| Merge {
        at,
        branch: reply.head_ref_name,
    }))
}

/// An open PR returned by the auto-merge sweep.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct AutoMergePr {
    pub(crate) number: u64,
    #[serde(default)]
    pub(crate) labels: Vec<IssueLabel>,
    #[serde(default, rename = "headRefName")]
    pub(crate) head_ref_name: String,
    #[serde(default, rename = "headRefOid")]
    pub(crate) head_ref_oid: String,
    #[serde(default, rename = "baseRefName")]
    pub(crate) base_ref_name: String,
}

/// List open PRs that carry the `gru:auto-merge` label.
///
/// Returns up to 100 results. Logs a warning when exactly 100 results are
/// returned, which may indicate the list was truncated (it is impossible to
/// distinguish exactly-100 from truncated-at-100 without fetching more).
pub(crate) async fn list_auto_merge_prs(
    host: &str,
    owner: &str,
    repo: &str,
) -> Result<Vec<AutoMergePr>> {
    let repo_full = repo_slug(owner, repo);
    let stdout = run_gh(
        host,
        &[
            "pr",
            "list",
            "--repo",
            &repo_full,
            "--label",
            labels::AUTO_MERGE,
            "--state",
            "open",
            "--json",
            "number,labels,headRefName,headRefOid,baseRefName",
            "--limit",
            "100",
        ],
    )
    .await?;

    let items: Vec<AutoMergePr> =
        serde_json::from_str(&stdout).context("Failed to parse gh pr list (auto-merge) JSON")?;

    if items.len() == 100 {
        log::warn!(
            "⚠️  Auto-merge sweep: gh pr list returned exactly 100 results for {}/{} — some PRs may have been truncated",
            owner,
            repo
        );
    }

    Ok(items)
}

/// Simple struct to hold issue information from gh CLI
#[derive(Debug, serde::Deserialize)]
pub(crate) struct IssueInfo {
    pub(crate) title: String,
    pub(crate) body: Option<String>,
    /// Labels attached to the issue (from `gh issue view --json labels`)
    #[serde(default)]
    pub(crate) labels: Vec<IssueLabel>,
}

/// Label info returned by `gh issue view --json labels`
#[derive(Debug, Clone, serde::Deserialize)]
pub(crate) struct IssueLabel {
    pub(crate) name: String,
}

/// Simple struct to hold PR information from gh CLI
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrInfo {
    pub(crate) title: String,
    pub(crate) body: Option<String>,
    pub(crate) head_ref_name: String,
}

/// Fetch PR details using gh CLI
///
/// # Arguments
/// * `owner` - Repository owner (user or organization)
/// * `repo` - Repository name
/// * `number` - PR number
pub(crate) async fn get_pr_via_cli(
    owner: &str,
    repo: &str,
    host: &str,
    number: u64,
) -> Result<PrInfo> {
    let repo_full = repo_slug(owner, repo);
    let number_str = number.to_string();
    let stdout = run_gh(
        host,
        &[
            "pr",
            "view",
            &number_str,
            "--repo",
            &repo_full,
            "--json",
            "title,body,headRefName",
        ],
    )
    .await?;

    let pr: PrInfo =
        serde_json::from_str(&stdout).context("Failed to parse gh pr view JSON output")?;

    Ok(pr)
}

/// Create a draft pull request using gh CLI
///
/// # Arguments
/// * `owner` - Repository owner
/// * `repo` - Repository name
/// * `branch` - Head branch name (source)
/// * `base` - Base branch name (target, usually "main")
/// * `title` - PR title
/// * `body` - PR description body (markdown supported)
///
/// Returns the PR number as a string
pub(crate) async fn create_draft_pr_via_cli(
    owner: &str,
    repo: &str,
    host: &str,
    branch: &str,
    base: &str,
    title: &str,
    body: &str,
) -> Result<String> {
    let repo_full = repo_slug(owner, repo);
    let stdout = run_gh(
        host,
        &[
            "pr", "create", "--repo", &repo_full, "--head", branch, "--base", base, "--title",
            title, "--body", body, "--draft",
        ],
    )
    .await?;

    parse_created_pr_number(stdout.trim(), owner, repo)
}

/// Extracts the PR number from the URL `gh pr create` prints.
///
/// That URL is a *web* URL, and its authority need not match the API endpoint:
/// an API at `ghe.example.com:8443` can return `https://ghe.example.com/...`,
/// and a `web_url` alias returns a different host entirely. Nor need the slug
/// match: a renamed or transferred repo answers for `--repo old/name` but
/// prints its current `new/name`. `gh` printed this URL for the `--repo` it
/// was given, so only its shape is checked — an HTTPS
/// `/<owner>/<repo>/pull/<N>` URL — and a slug mismatch is logged, not fatal.
fn parse_created_pr_number(pr_url: &str, owner: &str, repo: &str) -> Result<String> {
    let unexpected = || {
        anyhow!(
            "Unexpected GitHub PR URL format: {}. Expected: https://<host>/<owner>/<repo>/pull/NUMBER",
            pr_url
        )
    };
    let parts = crate::git::split_github_url(pr_url).ok_or_else(unexpected)?;
    if !matches!(parts.scheme, crate::git::GitUrlScheme::Https) {
        return Err(unexpected());
    }

    // Remove any query parameters or fragments before parsing
    let path = parts
        .rest
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('/');

    // Expected path: /owner/repo/pull/123
    let segments: Vec<&str> = path.split('/').collect();
    let [_, url_owner, url_repo, "pull", pr_number] = segments.as_slice() else {
        return Err(unexpected());
    };
    if url_owner.is_empty() || url_repo.is_empty() {
        return Err(unexpected());
    }
    if !url_owner.eq_ignore_ascii_case(owner) || !url_repo.eq_ignore_ascii_case(repo) {
        // Renamed or transferred repo: GitHub redirects the old slug.
        log::debug!(
            "gh pr create for {}/{} returned {}; repo was likely renamed or transferred",
            owner,
            repo,
            pr_url
        );
    }

    // Validate it's actually a number
    pr_number
        .parse::<u64>()
        .context(format!("PR number '{}' is not a valid integer", pr_number))?;

    Ok(pr_number.to_string())
}

/// Post a comment on an issue or PR using gh CLI
///
/// # Arguments
/// * `host` - GitHub hostname
/// * `owner` - Repository owner
/// * `repo` - Repository name
/// * `number` - Issue or PR number
/// * `body` - Comment body (markdown supported)
pub(crate) async fn post_comment_via_cli(
    host: &str,
    owner: &str,
    repo: &str,
    number: u64,
    body: &str,
) -> Result<()> {
    post_comment_for_id(host, owner, repo, number, body).await?;
    Ok(())
}

/// Like [`post_comment_via_cli`]. Returns the new comment's ID, if `gh` printed
/// its URL.
pub(crate) async fn post_comment_for_id(
    host: &str,
    owner: &str,
    repo: &str,
    number: u64,
    body: &str,
) -> Result<Option<u64>> {
    let repo_full = repo_slug(owner, repo);
    let number_str = number.to_string();
    let body = crate::progress_comments::tag_gru_comment(body);
    let stdout = run_gh(
        host,
        &[
            "issue",
            "comment",
            &number_str,
            "--repo",
            &repo_full,
            "--body",
            &body,
        ],
    )
    .await?;

    Ok(comment_id_from_url(&stdout))
}

/// The ID in `https://<host>/<owner>/<repo>/issues/42#issuecomment-<id>`.
fn comment_id_from_url(url: &str) -> Option<u64> {
    let (_, id) = url.trim().rsplit_once("#issuecomment-")?;
    id.parse().ok()
}

/// A comment on an issue, as listed by [`list_issue_comments`].
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct IssueThreadComment {
    pub(crate) id: u64,
    /// The global ID, which GraphQL uses too.
    #[serde(default)]
    pub(crate) node_id: Option<String>,
    pub(crate) body: Option<String>,
    /// `None` if the account was deleted.
    pub(crate) author: Option<String>,
    /// `User`, `Bot`, ...
    pub(crate) author_type: Option<String>,
    /// The author's relation to the repo: `OWNER`, `MEMBER`, `NONE`, ...
    pub(crate) association: Option<String>,
    #[serde(default)]
    pub(crate) created_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Lists the comments on an issue or PR, oldest first: all of them, or those
/// posted or edited after `since`.
pub(crate) async fn list_issue_comments(
    host: &str,
    owner: &str,
    repo: &str,
    number: u64,
    since: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Vec<IssueThreadComment>> {
    let since = since.map_or_else(String::new, |t| {
        format!("&since={}", t.format("%Y-%m-%dT%H:%M:%SZ"))
    });
    let endpoint = format!(
        "repos/{}/issues/{number}/comments?per_page=100{since}",
        repo_slug(owner, repo)
    );
    let jq = ".[] | {id, node_id, body, author: .user.login, author_type: .user.type, \
              association: .author_association, created_at}";
    let stdout = run_gh_with_retry(host, &["api", "--paginate", &endpoint, "--jq", jq])
        .await
        .with_context(|| format!("Failed to list the comments on issue #{number}"))?;
    let mut comments = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<Vec<IssueThreadComment>, _>>()
        .context("Failed to parse issue comments")?;
    comments.sort_by_key(|c| c.id);
    Ok(comments)
}

/// Check whether any of the given labels are present on an issue.
///
/// Returns the name of the first matching label, or `None` if none match.
pub async fn has_any_label_via_cli(
    host: &str,
    owner: &str,
    repo: &str,
    number: u64,
    labels: &[&str],
) -> Result<Option<String>> {
    let repo_full = repo_slug(owner, repo);
    let number_str = number.to_string();
    let stdout = run_gh(
        host,
        &[
            "issue",
            "view",
            &number_str,
            "--repo",
            &repo_full,
            "--json",
            "labels",
        ],
    )
    .await?;

    #[derive(serde::Deserialize)]
    struct LabelsOnly {
        #[serde(default)]
        labels: Vec<IssueLabel>,
    }

    let info: LabelsOnly =
        serde_json::from_str(&stdout).context("Failed to parse gh issue view labels JSON")?;

    Ok(info
        .labels
        .iter()
        .find(|l| labels.contains(&l.name.as_str()))
        .map(|l| l.name.clone()))
}

/// Edit labels on an issue using gh CLI (add and/or remove in a single call).
///
/// # Arguments
/// * `host` - GitHub hostname
/// * `owner` - Repository owner
/// * `repo` - Repository name
/// * `number` - Issue number
/// * `add` - Labels to add
/// * `remove` - Labels to remove
pub(crate) async fn edit_labels_via_cli(
    host: &str,
    owner: &str,
    repo: &str,
    number: u64,
    add: &[&str],
    remove: &[&str],
) -> Result<()> {
    edit_labels_with_retries(host, owner, repo, number, add, remove, None).await
}

/// [`edit_labels_via_cli`], retrying transient failures up to `max_retries`
/// times (`None`: fail fast, see [`run_gh`]).
async fn edit_labels_with_retries(
    host: &str,
    owner: &str,
    repo: &str,
    number: u64,
    add: &[&str],
    remove: &[&str],
    max_retries: Option<u32>,
) -> Result<()> {
    if add.is_empty() && remove.is_empty() {
        return Ok(());
    }

    let repo_full = repo_slug(owner, repo);
    let number_str = number.to_string();
    let mut args: Vec<&str> = vec!["issue", "edit", &number_str, "--repo", &repo_full];

    for label in add {
        args.push("--add-label");
        args.push(label);
    }
    for label in remove {
        args.push("--remove-label");
        args.push(label);
    }

    match max_retries {
        Some(max_retries) => run_gh_with_max_retries(host, &args, max_retries).await?,
        None => run_gh(host, &args).await?,
    };

    Ok(())
}

/// Create a label in a repository using gh CLI
///
/// Uses `--force` for idempotent behavior (updates if exists).
///
/// # Arguments
/// * `host` - GitHub hostname
/// * `owner` - Repository owner
/// * `repo` - Repository name
/// * `name` - Label name
/// * `color` - Hex color code (without # prefix)
/// * `description` - Label description
pub(crate) async fn create_label_via_cli(
    host: &str,
    owner: &str,
    repo: &str,
    name: &str,
    color: &str,
    description: &str,
) -> Result<()> {
    let repo_full = repo_slug(owner, repo);
    run_gh(
        host,
        &[
            "label",
            "create",
            name,
            "--repo",
            &repo_full,
            "--color",
            color,
            "-d",
            description,
            "--force",
        ],
    )
    .await?;

    Ok(())
}

/// Check gh CLI authentication status for a host
///
/// # Arguments
/// * `host` - GitHub hostname to check auth for
///
/// # Returns
/// * `Ok(())` if authenticated
/// * `Err(_)` if not authenticated or check failed
pub(crate) async fn check_auth_via_cli(host: &str) -> Result<()> {
    // `run_gh` resolves the endpoint again; passing it in keeps the two values
    // visibly identical (`gh_endpoint` passes a ported value through).
    let endpoint = gh_endpoint(host);
    run_gh(&endpoint, &["auth", "status", "--hostname", &endpoint]).await?;
    Ok(())
}

/// Claim an issue by transitioning labels: remove the ready label, add gru:in-progress.
///
/// Note: This function does not check whether the issue is already in-progress
/// before claiming it (no race-condition guard). Callers should verify the
/// issue state beforehand if multi-instance deployments are a concern.
///
/// # Arguments
/// * `host` - GitHub hostname
/// * `owner` - Repository owner
/// * `repo` - Repository name
/// * `number` - Issue number
/// * `ready_label` - The label to remove when claiming (e.g., `labels::TODO` or a custom daemon label)
pub(crate) async fn claim_issue_via_cli(
    host: &str,
    owner: &str,
    repo: &str,
    number: u64,
    ready_label: &str,
) -> Result<()> {
    edit_labels_via_cli(
        host,
        owner,
        repo,
        number,
        &[labels::IN_PROGRESS],
        &[ready_label],
    )
    .await
}

/// Mark an issue as done: add gru:done, remove in-progress/blocked/failed and
/// a leftover gru:waiting.
///
/// A resumed Minion can finish an issue that an earlier run blocked or failed.
///
/// # Arguments
/// * `host` - GitHub hostname
/// * `owner` - Repository owner
/// * `repo` - Repository name
/// * `number` - Issue number
pub(crate) async fn mark_issue_done_via_cli(
    host: &str,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<()> {
    let remove = [labels::IN_PROGRESS, labels::BLOCKED, labels::FAILED];
    let leftover = [labels::WAITING];
    transition_labels(
        host,
        owner,
        repo,
        number,
        labels::DONE,
        &remove,
        &leftover,
        None,
    )
    .await
}

/// Mark an issue as failed: add gru:failed, remove in-progress/blocked.
///
/// # Arguments
/// * `host` - GitHub hostname
/// * `owner` - Repository owner
/// * `repo` - Repository name
/// * `number` - Issue number
pub(crate) async fn mark_issue_failed_via_cli(
    host: &str,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<()> {
    let remove = [labels::IN_PROGRESS, labels::BLOCKED];
    let leftover = [labels::WAITING];
    transition_labels(
        host,
        owner,
        repo,
        number,
        labels::FAILED,
        &remove,
        &leftover,
        None,
    )
    .await
}

/// Remove `gru:blocked` label from a PR and restore `gru:in-progress` on the issue.
///
/// The CI escalation path adds `gru:blocked` to the **PR** via `gh pr edit`,
/// so removal must also target the PR. The issue gets `gru:in-progress`
/// restored since `mark_issue_blocked_via_cli` removed it.
///
/// Idempotent: silently succeeds if the label is not present.
pub(crate) async fn remove_blocked_label(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    issue_number: u64,
) -> Result<()> {
    remove_blocked_label_from_pr(host, owner, repo, pr_number).await?;

    // Restore gru:in-progress on the issue (blocking removed it)
    let _ = edit_labels_via_cli(
        host,
        owner,
        repo,
        issue_number,
        &[labels::IN_PROGRESS],
        &[labels::BLOCKED],
    )
    .await;

    Ok(())
}

/// Remove `gru:blocked` from a PR, where the CI escalation path adds it.
///
/// Idempotent: silently succeeds if the label is not present.
pub(crate) async fn remove_blocked_label_from_pr(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> Result<()> {
    let repo_full = repo_slug(owner, repo);
    let pr_str = pr_number.to_string();

    // Ignore "not found" errors — label may not be present
    if let Err(e) = run_gh(
        host,
        &[
            "pr",
            "edit",
            &pr_str,
            "--repo",
            &repo_full,
            "--remove-label",
            labels::BLOCKED,
        ],
    )
    .await
    {
        let msg = e.to_string();
        if !msg.contains("404") && !msg.contains("not found") {
            return Err(e);
        }
    }

    Ok(())
}

/// Mark an issue as blocked: add gru:blocked, remove in-progress/done/failed.
///
/// Removes all state labels to ensure a clean transition regardless of
/// which phase triggered the block.
///
/// # Arguments
/// * `host` - GitHub hostname
/// * `owner` - Repository owner
/// * `repo` - Repository name
/// * `number` - Issue number
pub(crate) async fn mark_issue_blocked_via_cli(
    host: &str,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<()> {
    let remove = [labels::IN_PROGRESS, labels::DONE, labels::FAILED];
    let leftover = [labels::WAITING];
    transition_labels(
        host,
        owner,
        repo,
        number,
        labels::BLOCKED,
        &remove,
        &leftover,
        None,
    )
    .await
}

/// Adds the state label `add` to an issue and removes those of `remove` and
/// `leftover` that it has.
///
/// Looks first, because `gh` fails on removing a label the repo doesn't have.
/// If the labels can't be read, tries to remove all of `remove`, but not
/// `leftover`: labels an earlier transition should already have removed.
#[allow(clippy::too_many_arguments)]
async fn transition_labels(
    host: &str,
    owner: &str,
    repo: &str,
    number: u64,
    add: &str,
    remove: &[&str],
    leftover: &[&str],
    max_retries: Option<u32>,
) -> Result<()> {
    let present = match get_issue_via_cli(owner, repo, host, number).await {
        Ok(issue) => remove
            .iter()
            .chain(leftover)
            .copied()
            .filter(|label| {
                issue
                    .labels
                    .iter()
                    .any(|l| l.name.eq_ignore_ascii_case(label))
            })
            .collect(),
        Err(e) => {
            log::debug!("Failed to read the labels of issue #{number}: {e:#}");
            remove.to_vec()
        }
    };
    edit_labels_with_retries(host, owner, repo, number, &[add], &present, max_retries).await
}

/// [`transition_labels`] with retries, creating the label `add` if the repo
/// doesn't have it (e.g. because it was set up by an older Gru version).
async fn transition_creating_label(
    host: &str,
    owner: &str,
    repo: &str,
    number: u64,
    add: &str,
    remove: &[&str],
) -> Result<()> {
    let retries = Some(DEFAULT_MAX_RETRIES);
    let Err(e) = transition_labels(host, owner, repo, number, add, remove, &[], retries).await
    else {
        return Ok(());
    };
    if !format!("{e:#}").contains(&format!("'{add}' not found")) {
        return Err(e);
    }
    let (color, description) =
        labels::get_label_info(add).with_context(|| format!("{add} is not in ALL_LABELS"))?;
    create_label_via_cli(host, owner, repo, add, color, description).await?;
    transition_labels(host, owner, repo, number, add, remove, &[], retries).await
}

/// Mark an issue as waiting for an answer: add gru:waiting, remove
/// in-progress/blocked/failed.
pub(crate) async fn mark_issue_waiting_via_cli(
    host: &str,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<()> {
    let remove = [labels::IN_PROGRESS, labels::BLOCKED, labels::FAILED];
    transition_creating_label(host, owner, repo, number, labels::WAITING, &remove).await
}

/// Mark a waiting issue as being worked on again: add gru:in-progress, remove
/// gru:waiting.
pub(crate) async fn mark_issue_resumed_via_cli(
    host: &str,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<()> {
    let remove = [labels::WAITING];
    transition_creating_label(host, owner, repo, number, labels::IN_PROGRESS, &remove).await
}

// ============================================================================
// PR Review Deduplication
// ============================================================================

/// A single PR review returned by the GitHub reviews API.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct PrReview {
    pub(crate) user: ReviewUser,
    pub(crate) commit_id: String,
    pub(crate) state: String,
}

/// The user portion of a PR review response.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct ReviewUser {
    pub(crate) login: String,
}

/// Sanitize a GitHub display name for safe embedding in a prompt.
///
/// Strips control characters and backticks (to prevent code-span breakage),
/// caps the result at 100 characters, and returns the login if the name
/// is empty after sanitization.
pub(crate) fn sanitize_display_name(name: &str, login: &str) -> String {
    let sanitized: String = name
        .trim()
        .chars()
        .filter(|c| !c.is_control() && *c != '`')
        .take(100)
        .collect();
    if sanitized.is_empty() {
        login.to_string()
    } else {
        sanitized
    }
}

/// Fetch the display name for a GitHub user, falling back to their login.
///
/// Fetches the full user JSON from `gh api /users/{login}` and extracts the
/// `name` field. A JSON-null `name` is treated as absent (falls back to the
/// login); a non-null string value (including a literal "null" display name)
/// is used as-is after sanitization. On API error or parse failure, logs a
/// warning and returns the login.
///
/// Results are cached by the `gh` CLI for 5 minutes to reduce rate-limit
/// pressure during PR monitoring cycles.
pub(crate) async fn get_user_display_name(host: &str, login: &str) -> String {
    let endpoint = format!("users/{login}");
    match run_gh(host, &["api", &endpoint, "--cache", "300s"]).await {
        Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(value) => {
                let name = value["name"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_default();
                sanitize_display_name(&name, login)
            }
            Err(e) => {
                log::warn!("Failed to parse display name response for {}: {}", login, e);
                login.to_string()
            }
        },
        Err(e) => {
            log::warn!("Failed to fetch display name for {}: {}", login, e);
            login.to_string()
        }
    }
}

/// Returns the login of the currently authenticated `gh` CLI user.
///
/// Uses `gh api user` to fetch the authenticated account. Returns an error
/// if `gh` is not authenticated or the API call fails.
pub(crate) async fn get_authenticated_user(host: &str) -> Result<String> {
    let stdout = run_gh(host, &["api", "user", "--cache", "60s", "--jq", ".login"]).await?;

    let login = stdout.trim().to_string();
    if login.is_empty() {
        return Err(anyhow!("gh api user returned empty login"));
    }
    Ok(login)
}

/// Fetch all reviews for a PR from the GitHub API (paginated).
///
/// Uses `--paginate --jq '.[]'` to handle PRs with more than 30 reviews,
/// producing a newline-delimited JSON stream that is then collected into a Vec.
pub(crate) async fn list_pr_reviews(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
) -> Result<Vec<PrReview>> {
    let endpoint = format!("repos/{}/{}/pulls/{}/reviews", owner, repo, pr_number);
    // No --cache: this is called by has_gru_review_for_sha as a pre-write
    // dedup guard, so it must see the latest reviews to avoid duplicates.
    let stdout = run_gh(host, &["api", &endpoint, "--paginate", "--jq", ".[]"]).await?;

    // --paginate --jq '.[]' outputs one JSON object per line (NDJSON).
    parse_pr_reviews_ndjson(&stdout)
}

/// Parse a newline-delimited JSON stream of PR review objects.
///
/// `--paginate --jq '.[]'` emits one JSON object per line; this helper
/// is extracted for unit testing without network access.
pub(crate) fn parse_pr_reviews_ndjson(ndjson: &str) -> Result<Vec<PrReview>> {
    let mut reviews = Vec::new();
    for line in ndjson.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let review: PrReview =
            serde_json::from_str(line).context("Failed to parse PR review JSON line")?;
        reviews.push(review);
    }
    Ok(reviews)
}

/// Check whether the authenticated gh user has already posted a non-dismissed,
/// non-pending review for the given HEAD SHA on the specified PR.
///
/// Returns `true` if a review already exists (skip posting another).
/// Returns `false` if no review found or on API error (fail open).
///
/// # Race condition note
/// If two minions enter this check simultaneously, both may see `false` and both
/// proceed to post a review. This is a narrow window with low consequence (one
/// extra review comment) and is not worth a distributed lock for V1.
pub(crate) async fn has_gru_review_for_sha(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    head_sha: &str,
) -> bool {
    match check_gru_review_for_sha(host, owner, repo, pr_number, head_sha).await {
        Ok(exists) => exists,
        Err(e) => {
            log::warn!("⚠️  Review dedup check failed (proceeding): {:#}", e);
            false
        }
    }
}

/// Like [`has_gru_review_for_sha`], but returns lookup errors to the caller
/// instead of logging a warning and failing open.
pub(crate) async fn check_gru_review_for_sha(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    head_sha: &str,
) -> Result<bool> {
    // TODO: the authenticated user is stable for the lifetime of a process; a
    // OnceLock<String> or a caller-supplied parameter could avoid this extra
    // `gh api user` call on each invocation. Not worth the complexity at V1
    // call frequency (once per monitor_pr_lifecycle entry and once per explicit
    // `gru review`), but revisit if this ever gets hot-path callers.
    let gh_user = get_authenticated_user(host)
        .await
        .context("Could not get authenticated user")?;
    let reviews = list_pr_reviews(host, owner, repo, pr_number)
        .await
        .context("Could not fetch PR reviews")?;
    Ok(review_exists_for_sha(&reviews, &gh_user, head_sha))
}

/// Pure helper: given a list of reviews, a user login, and a SHA, determine
/// whether the user already has a submitted, non-dismissed review for that commit.
///
/// `PENDING` reviews (drafted but not yet submitted) and `DISMISSED` reviews do not
/// count — both should allow a new review to be posted.
///
/// Extracted for unit testing without network access.
pub(crate) fn review_exists_for_sha(reviews: &[PrReview], user_login: &str, sha: &str) -> bool {
    reviews.iter().any(|r| {
        r.user.login == user_login
            && r.commit_id == sha
            && r.state != "DISMISSED"
            && r.state != "PENDING"
    })
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // --- review_exists_for_sha tests ---

    fn make_review(login: &str, commit_id: &str, state: &str) -> PrReview {
        PrReview {
            user: ReviewUser {
                login: login.to_string(),
            },
            commit_id: commit_id.to_string(),
            state: state.to_string(),
        }
    }

    #[test]
    fn test_review_exists_matching_review() {
        let reviews = vec![make_review("gru-bot", "abc123", "APPROVED")];
        assert!(review_exists_for_sha(&reviews, "gru-bot", "abc123"));
    }

    #[test]
    fn test_review_exists_dismissed_is_ignored() {
        let reviews = vec![make_review("gru-bot", "abc123", "DISMISSED")];
        assert!(!review_exists_for_sha(&reviews, "gru-bot", "abc123"));
    }

    #[test]
    fn test_review_exists_different_sha() {
        let reviews = vec![make_review("gru-bot", "abc123", "APPROVED")];
        assert!(!review_exists_for_sha(&reviews, "gru-bot", "deadbeef"));
    }

    #[test]
    fn test_review_exists_different_user() {
        let reviews = vec![make_review("other-bot", "abc123", "APPROVED")];
        assert!(!review_exists_for_sha(&reviews, "gru-bot", "abc123"));
    }

    #[test]
    fn test_review_exists_empty_list() {
        assert!(!review_exists_for_sha(&[], "gru-bot", "abc123"));
    }

    #[test]
    fn test_review_exists_multiple_reviews_one_matches() {
        let reviews = vec![
            make_review("human-reviewer", "abc123", "APPROVED"),
            make_review("gru-bot", "abc123", "COMMENTED"),
            make_review("gru-bot", "oldsha", "APPROVED"),
        ];
        assert!(review_exists_for_sha(&reviews, "gru-bot", "abc123"));
    }

    #[test]
    fn test_review_exists_pending_is_ignored() {
        // A PENDING review was never submitted; should not block re-review
        let reviews = vec![make_review("gru-bot", "abc123", "PENDING")];
        assert!(!review_exists_for_sha(&reviews, "gru-bot", "abc123"));
    }

    #[test]
    fn test_review_exists_commented_state_counts() {
        let reviews = vec![make_review("gru-bot", "abc123", "COMMENTED")];
        assert!(review_exists_for_sha(&reviews, "gru-bot", "abc123"));
    }

    #[test]
    fn test_review_exists_changes_requested_counts() {
        let reviews = vec![make_review("gru-bot", "abc123", "CHANGES_REQUESTED")];
        assert!(review_exists_for_sha(&reviews, "gru-bot", "abc123"));
    }

    #[test]
    fn test_pr_review_deserialize() {
        let json = r#"[
            {"user": {"login": "gru-bot"}, "commit_id": "abc123", "state": "APPROVED"},
            {"user": {"login": "human"}, "commit_id": "abc123", "state": "CHANGES_REQUESTED"}
        ]"#;
        let reviews: Vec<PrReview> = serde_json::from_str(json).unwrap();
        assert_eq!(reviews.len(), 2);
        assert_eq!(reviews[0].user.login, "gru-bot");
        assert_eq!(reviews[0].commit_id, "abc123");
        assert_eq!(reviews[0].state, "APPROVED");
    }

    #[test]
    fn test_parse_pr_reviews_ndjson() {
        // Exercises the actual parsing path used by list_pr_reviews
        let ndjson = concat!(
            "{\"user\":{\"login\":\"gru-bot\"},\"commit_id\":\"abc123\",\"state\":\"APPROVED\"}\n",
            "{\"user\":{\"login\":\"human\"},\"commit_id\":\"abc123\",\"state\":\"CHANGES_REQUESTED\"}\n",
            "\n", // blank line should be skipped
        );
        let reviews = parse_pr_reviews_ndjson(ndjson).unwrap();
        assert_eq!(reviews.len(), 2);
        assert_eq!(reviews[0].user.login, "gru-bot");
        assert_eq!(reviews[1].state, "CHANGES_REQUESTED");
    }

    #[test]
    fn test_parse_pr_reviews_ndjson_empty() {
        let reviews = parse_pr_reviews_ndjson("").unwrap();
        assert!(reviews.is_empty());
    }

    // --- infer_github_host tests ---

    #[test]
    fn test_infer_github_host_public_owner() {
        assert_eq!(infer_github_host("octocat", None), "github.com");
    }

    #[test]
    fn test_infer_github_host_empty() {
        assert_eq!(infer_github_host("", None), "github.com");
    }

    #[test]
    fn test_infer_github_host_with_injected_config() {
        use crate::config::{GhHostConfig, LabConfig};
        use std::collections::HashMap;

        let mut hosts = HashMap::new();
        hosts.insert(
            "corp".to_string(),
            GhHostConfig {
                host: "github.corp.example.com".to_string(),
                web_url: None,
                ..Default::default()
            },
        );

        let cfg = LabConfig {
            github_hosts: hosts,
            daemon: crate::config::DaemonConfig {
                repos: vec!["corp:acme/widgets".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };

        // Owner present in config -> returns GHE host
        assert_eq!(
            infer_github_host("acme", Some(&cfg)),
            "github.corp.example.com"
        );
        // Owner not in config -> falls back to github.com
        assert_eq!(infer_github_host("unknown", Some(&cfg)), "github.com");
    }

    // --- IssueInfo deserialization tests ---

    #[test]
    fn test_issue_info_deserialize_full() {
        let json = r#"{"number": 42, "title": "Fix the bug", "body": "Details here"}"#;
        let info: IssueInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.title, "Fix the bug");
        assert_eq!(info.body.as_deref(), Some("Details here"));
    }

    #[test]
    fn test_issue_info_deserialize_null_body() {
        let json = r#"{"number": 1, "title": "No body", "body": null}"#;
        let info: IssueInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.title, "No body");
        assert!(info.body.is_none());
    }

    #[test]
    fn test_issue_info_deserialize_missing_body() {
        // serde treats a missing Option<T> field as None by default
        let json = r#"{"number": 5, "title": "Minimal"}"#;
        let info: IssueInfo = serde_json::from_str(json).unwrap();
        assert!(info.body.is_none());
    }

    #[test]
    fn test_issue_info_deserialize_extra_fields() {
        let json = r#"{"number": 10, "title": "Has extras", "body": "body", "labels": [], "url": "https://example.com"}"#;
        let info: IssueInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.title, "Has extras");
    }

    #[test]
    fn test_issue_info_deserialize_missing_title() {
        let json = r#"{"number": 5}"#;
        let result: Result<IssueInfo, _> = serde_json::from_str(json);
        assert!(result.is_err());
    }

    // --- CandidateIssue deserialization tests ---

    #[test]
    fn test_candidate_issue_deserialize() {
        let json = r#"[{"number": 1}, {"number": 42}, {"number": 100}]"#;
        let items: Vec<CandidateIssue> = serde_json::from_str(json).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].number, 1);
        assert_eq!(items[1].number, 42);
        assert_eq!(items[2].number, 100);
    }

    #[test]
    fn test_candidate_issue_deserialize_empty() {
        let json = "[]";
        let items: Vec<CandidateIssue> = serde_json::from_str(json).unwrap();
        assert!(items.is_empty());
    }

    #[test]
    fn test_candidate_issue_deserialize_extra_fields() {
        let json = r#"[{"number": 5, "title": "ignored", "url": "https://example.com"}]"#;
        let items: Vec<CandidateIssue> = serde_json::from_str(json).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].number, 5);
    }

    #[test]
    fn test_candidate_issue_deserialize_missing_number() {
        let json = r#"[{"title": "no number"}]"#;
        let result: Result<Vec<CandidateIssue>, _> = serde_json::from_str(json);
        assert!(result.is_err());
    }

    #[test]
    fn test_candidate_issue_with_body() {
        let json = r#"[{"number": 7, "body": "**Blocked by:** #3, #5"}]"#;
        let items: Vec<CandidateIssue> = serde_json::from_str(json).unwrap();
        assert_eq!(items[0].number, 7);
        assert_eq!(items[0].body.as_deref(), Some("**Blocked by:** #3, #5"));
    }

    #[test]
    fn test_candidate_issue_null_body() {
        let json = r#"[{"number": 8, "body": null}]"#;
        let items: Vec<CandidateIssue> = serde_json::from_str(json).unwrap();
        assert_eq!(items[0].number, 8);
        assert!(items[0].body.is_none());
    }

    #[test]
    fn test_candidate_issue_missing_body() {
        let json = r#"[{"number": 9}]"#;
        let items: Vec<CandidateIssue> = serde_json::from_str(json).unwrap();
        assert_eq!(items[0].number, 9);
        assert!(items[0].body.is_none());
    }

    // --- Search query construction tests ---

    #[test]
    fn test_build_ready_issues_search_query_simple() {
        let query = build_ready_issues_search_query("gru:todo");
        assert_eq!(
            query,
            "label:\"gru:todo\" -is:blocked -label:\"gru:blocked\" -label:\"gru:waiting\" \
             -label:\"gru:in-progress\""
        );
    }

    #[test]
    fn test_build_ready_issues_search_query_with_spaces() {
        let query = build_ready_issues_search_query("ready for minion");
        assert!(query.starts_with("label:\"ready for minion\""));
    }

    #[test]
    fn test_build_ready_issues_search_query_escapes_quotes() {
        let query = build_ready_issues_search_query(r#"label"with"quotes"#);
        // Input quotes are escaped: label"with"quotes → label\"with\"quotes
        assert!(query.starts_with(r#"label:"label\"with\"quotes""#));
    }

    #[test]
    fn test_build_ready_issues_search_query_escapes_backslashes() {
        let query = build_ready_issues_search_query(r"back\slash");
        // Input backslash is escaped: back\slash → back\\slash
        assert!(query.starts_with(r#"label:"back\\slash""#));
    }

    // --- gh_cli_command tests ---

    #[test]
    fn test_gh_cli_command_github_com() {
        let cmd = gh_cli_command("github.com");
        // Should use "gh" binary
        assert_eq!(cmd.as_std().get_program(), "gh");
        // Should always set GH_HOST for deterministic host selection
        let gh_host = cmd
            .as_std()
            .get_envs()
            .find(|(k, _)| *k == "GH_HOST")
            .and_then(|(_, v)| v)
            .map(|v| v.to_str().unwrap().to_string());
        assert_eq!(gh_host.as_deref(), Some("github.com"));
    }

    #[test]
    fn test_gh_cli_command_ghe_host() {
        let cmd = gh_cli_command("git.example.com");
        // Should still use "gh" binary (not "ghe")
        assert_eq!(cmd.as_std().get_program(), "gh");
        // Should set GH_HOST for non-github.com hosts
        let gh_host = cmd
            .as_std()
            .get_envs()
            .find(|(k, _)| *k == "GH_HOST")
            .and_then(|(_, v)| v)
            .map(|v| v.to_str().unwrap().to_string());
        assert_eq!(gh_host.as_deref(), Some("git.example.com"));
    }

    // --- gh endpoint tests ---
    //
    // These mirror the `remote_gh_host` tests in `git.rs` for the autonomous
    // path. Tests that touch the process-wide table use hosts no other test
    // uses, since tests share the process.

    fn ghe_registry(host: &str, web_url: Option<&str>) -> crate::config::HostRegistry {
        let mut config = crate::config::LabConfig::default();
        config.github_hosts.insert(
            "ghe".to_string(),
            crate::config::GhHostConfig {
                host: host.to_string(),
                web_url: web_url.map(str::to_string),
                ..Default::default()
            },
        );
        crate::config::HostRegistry::from_config(&config)
    }

    fn gh_host_env(cmd: &Command) -> Option<String> {
        cmd.as_std()
            .get_envs()
            .find(|(k, _)| *k == "GH_HOST")
            .and_then(|(_, v)| v)
            .map(|v| v.to_str().unwrap().to_string())
    }

    #[test]
    fn test_gh_cli_command_reattaches_recorded_port() {
        let host = "ported-remote.ghe.test";
        let registry = ghe_registry(host, None);
        record_gh_endpoint_from_remote(&format!("https://{host}:8443/owner/repo.git"), &registry);

        // Callers keep passing the portless identity…
        assert_eq!(
            gh_host_env(&gh_cli_command(host)).as_deref(),
            Some("ported-remote.ghe.test:8443")
        );
        // …case-insensitively.
        assert_eq!(
            gh_endpoint("Ported-Remote.GHE.test"),
            "ported-remote.ghe.test:8443"
        );
    }

    #[test]
    fn test_gh_endpoint_from_issue_url_port() {
        let host = "ported-issue-url.ghe.test";
        let registry = ghe_registry(host, None);
        record_gh_endpoint_from_web_url(
            &format!("https://{host}:8443/owner/repo/issues/42"),
            &registry,
        );
        assert_eq!(gh_endpoint(host), "ported-issue-url.ghe.test:8443");
    }

    #[test]
    fn test_gh_endpoint_ignores_explicit_default_port() {
        let host = "default-port.ghe.test";
        let registry = ghe_registry(host, None);
        record_gh_endpoint_from_web_url(
            &format!("https://{host}:443/owner/repo/issues/1"),
            &registry,
        );
        assert_eq!(gh_endpoint(host), host);
    }

    #[test]
    fn test_gh_endpoint_drops_web_url_port() {
        // A web_url alias's port belongs to the web UI, not the API host.
        let host = "web-alias-api.ghe.test";
        let registry = ghe_registry(host, Some("https://web-alias-ui.ghe.test:9443"));
        record_gh_endpoint_from_web_url(
            "https://web-alias-ui.ghe.test:9443/owner/repo/pull/7",
            &registry,
        );
        assert_eq!(gh_endpoint(host), host);
    }

    #[test]
    fn test_gh_endpoint_ignores_portless_and_unknown() {
        let host = "portless-remote.ghe.test";
        let registry = ghe_registry(host, None);
        record_gh_endpoint_from_remote(&format!("git@{host}:owner/repo.git"), &registry);
        record_gh_endpoint_from_remote("https://unknown.ghe.test:8443/owner/repo.git", &registry);
        assert_eq!(gh_endpoint(host), host);
        assert_eq!(gh_endpoint("unknown.ghe.test"), "unknown.ghe.test");
    }

    #[test]
    fn test_parse_created_pr_number() {
        let parse = |url| parse_created_pr_number(url, "owner", "repo");
        assert_eq!(parse("https://github.com/owner/repo/pull/7").unwrap(), "7");
        assert_eq!(
            parse("https://github.com/owner/repo/pull/7?x=1").unwrap(),
            "7"
        );
        assert_eq!(parse("https://github.com/Owner/Repo/pull/7/").unwrap(), "7");
        // The web URL's authority need not match the API endpoint: the API can
        // be on :8443 while the web URL is portless, ported, on :443, or on a
        // `web_url` alias host.
        assert_eq!(
            parse("https://ghe.example.com/owner/repo/pull/12").unwrap(),
            "12"
        );
        assert_eq!(
            parse("https://ghe.example.com:8443/owner/repo/pull/12").unwrap(),
            "12"
        );
        assert_eq!(
            parse("https://ghe.example.com:443/owner/repo/pull/12").unwrap(),
            "12"
        );
        assert_eq!(
            parse("https://ghe-web.example.com:9443/owner/repo/pull/12").unwrap(),
            "12"
        );
        // A renamed or transferred repo prints its new slug; still a success.
        assert_eq!(
            parse("https://github.com/new-owner/repo/pull/7").unwrap(),
            "7"
        );
        assert_eq!(
            parse("https://github.com/owner/renamed/pull/7").unwrap(),
            "7"
        );
        // Wrong resource, wrong scheme, a bad shape, or a non-number are rejected.
        assert!(parse("https://github.com//repo/pull/7").is_err());
        assert!(parse("https://github.com/owner/repo/issues/7").is_err());
        assert!(parse("http://github.com/owner/repo/pull/7").is_err());
        assert!(parse("https://github.com/owner/repo/pull/x").is_err());
        assert!(parse("https://github.com/owner/repo/pull/7/files").is_err());
    }

    #[test]
    fn test_explicit_default_port_clears_learned_endpoint() {
        let host = "clears-port.ghe.test";
        let registry = ghe_registry(host, None);
        record_gh_endpoint_from_remote(&format!("https://{host}:8443/owner/repo.git"), &registry);
        assert_eq!(gh_endpoint(host), "clears-port.ghe.test:8443");

        // A portless SSH remote says nothing about the port and leaves it be.
        record_gh_endpoint_from_remote(&format!("git@{host}:owner/repo.git"), &registry);
        record_gh_endpoint_from_remote(&format!("https://{host}/owner/repo.git"), &registry);
        assert_eq!(gh_endpoint(host), "clears-port.ghe.test:8443");

        // An explicit :443 on the API host does.
        record_gh_endpoint_from_remote(&format!("https://{host}:443/owner/repo.git"), &registry);
        assert_eq!(gh_endpoint(host), host);
    }

    #[test]
    fn test_same_host_web_url_keeps_learned_api_port() {
        // web_url shares the API's hostname and differs only by port.
        let host = "same-host-alias.ghe.test";
        let registry = ghe_registry(host, Some("https://same-host-alias.ghe.test:443"));
        record_gh_endpoint_from_web_url(
            &format!("https://{host}:8443/owner/repo/issues/1"),
            &registry,
        );
        assert_eq!(gh_endpoint(host), "same-host-alias.ghe.test:8443");

        // A web URL on that alias's authority, with or without the explicit
        // :443, neither clears nor replaces the API port.
        record_gh_endpoint_from_web_url(
            &format!("https://{host}:443/owner/repo/pull/2"),
            &registry,
        );
        record_gh_endpoint_from_web_url(&format!("https://{host}/owner/repo/pull/2"), &registry);
        assert_eq!(gh_endpoint(host), "same-host-alias.ghe.test:8443");
    }

    #[test]
    fn test_same_host_web_url_port_is_not_recorded_as_api_port() {
        let host = "same-host-web-port.ghe.test";
        let registry = ghe_registry(host, Some("https://same-host-web-port.ghe.test:9443"));
        record_gh_endpoint_from_web_url(
            &format!("https://{host}:9443/owner/repo/pull/2"),
            &registry,
        );
        assert_eq!(gh_endpoint(host), host);
        // The API's own port on the same hostname is still learned.
        record_gh_endpoint_from_remote(&format!("https://{host}:8443/owner/repo.git"), &registry);
        assert_eq!(gh_endpoint(host), "same-host-web-port.ghe.test:8443");
    }

    #[test]
    fn test_remote_on_shared_api_and_web_authority_keeps_port() {
        // API and web UI share one authority; the repo is cloned from it.
        let host = "shared-authority.ghe.test";
        let registry = ghe_registry(host, Some("https://shared-authority.ghe.test:8443"));
        record_gh_endpoint_from_remote(&format!("https://{host}:8443/owner/repo.git"), &registry);
        assert_eq!(gh_endpoint(host), "shared-authority.ghe.test:8443");
        // The interactive path agrees.
        assert_eq!(
            crate::git::remote_gh_host(&format!("https://{host}:8443/owner/repo.git"), &registry)
                .as_deref(),
            Some("shared-authority.ghe.test:8443")
        );
        // A web link on that authority neither replaces nor clears it.
        record_gh_endpoint_from_web_url(
            &format!("https://{host}:8443/owner/repo/pull/3"),
            &registry,
        );
        assert_eq!(gh_endpoint(host), "shared-authority.ghe.test:8443");
    }

    #[test]
    fn test_web_alias_default_port_keeps_learned_endpoint() {
        let host = "alias-keeps-port.ghe.test";
        let registry = ghe_registry(host, Some("https://alias-keeps-port-ui.ghe.test"));
        record_gh_endpoint_from_remote(&format!("https://{host}:8443/owner/repo.git"), &registry);
        // The web UI's :443 is not the API host's port.
        record_gh_endpoint_from_web_url(
            "https://alias-keeps-port-ui.ghe.test:443/owner/repo/pull/1",
            &registry,
        );
        assert_eq!(gh_endpoint(host), "alias-keeps-port.ghe.test:8443");
    }

    #[test]
    fn test_gh_endpoints_env_round_trip() {
        let mut map = std::collections::BTreeMap::new();
        assert_eq!(encode_gh_endpoints(&map), None);
        map.insert("a.ghe.test".to_string(), "a.ghe.test:8443".to_string());
        map.insert("b.ghe.test".to_string(), "b.ghe.test:9443".to_string());
        let encoded = encode_gh_endpoints(&map).unwrap();
        assert_eq!(
            decode_gh_endpoints(&encoded).collect::<Vec<_>>(),
            vec!["a.ghe.test:8443", "b.ghe.test:9443"]
        );
    }

    #[test]
    fn test_decode_gh_endpoints_skips_malformed_entries() {
        let decoded: Vec<_> = decode_gh_endpoints(
            " ok.ghe.test:8443 ,portless.ghe.test,,bad:port:1:2,x/y:1,:8443,host:abc",
        )
        .collect();
        assert_eq!(decoded, vec!["ok.ghe.test:8443"]);
    }

    fn forwarded_env(cmd: &std::process::Command) -> Option<Option<String>> {
        cmd.get_envs()
            .find(|(k, _)| *k == GH_ENDPOINTS_ENV)
            .map(|(_, v)| v.map(|v| v.to_str().unwrap().to_string()))
    }

    #[test]
    fn test_empty_endpoint_table_removes_inherited_env() {
        let mut cmd = std::process::Command::new("gru");
        apply_gh_endpoints_env(&mut cmd, &std::collections::BTreeMap::new());
        // `Some(None)` is an explicit removal, not "left to inherit".
        assert_eq!(forwarded_env(&cmd), Some(None));
    }

    #[test]
    fn test_import_clear_forward_does_not_resurrect_port() {
        let host = "import-clear.ghe.test";
        let registry = ghe_registry(host, None);
        import_gh_endpoints(&format!("{host}:8443"));
        assert_eq!(gh_endpoint(host), "import-clear.ghe.test:8443");

        // An authoritative remote on the default port clears it…
        record_gh_endpoint_from_remote(&format!("https://{host}:443/owner/repo.git"), &registry);
        assert_eq!(gh_endpoint(host), host);

        // …and the child must not get the imported :8443 back.
        let mut cmd = std::process::Command::new("gru");
        forward_gh_endpoints(&mut cmd);
        match forwarded_env(&cmd) {
            Some(Some(value)) => assert!(!value.contains(host), "{value}"),
            Some(None) => {}
            None => panic!("{GH_ENDPOINTS_ENV} must be set or removed explicitly"),
        }
    }

    #[test]
    fn test_forward_gh_endpoints_hands_over_a_web_url_shadowed_port() {
        // The worker URL would be ignored as a web link on this shared
        // authority, so the port must travel in the environment instead.
        let host = "forwarded.ghe.test";
        let registry = ghe_registry(host, Some("https://forwarded.ghe.test:8443"));
        record_gh_endpoint_from_remote(&format!("https://{host}:8443/owner/repo.git"), &registry);
        record_gh_endpoint_from_web_url(
            &format!("https://{host}:8443/owner/repo/issues/1"),
            &registry,
        );

        let mut cmd = std::process::Command::new("gru");
        forward_gh_endpoints(&mut cmd);
        let value = cmd
            .get_envs()
            .find(|(k, _)| *k == GH_ENDPOINTS_ENV)
            .and_then(|(_, v)| v)
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap();
        assert!(
            decode_gh_endpoints(&value).any(|e| e == "forwarded.ghe.test:8443"),
            "{value}"
        );
    }

    #[test]
    fn test_lookup_gh_endpoint_passes_through_ported_value() {
        let mut map = std::collections::BTreeMap::new();
        map.insert(
            "ghe.example.com".to_string(),
            "ghe.example.com:8443".to_string(),
        );
        assert_eq!(
            lookup_gh_endpoint(&map, "ghe.example.com"),
            "ghe.example.com:8443"
        );
        assert_eq!(
            lookup_gh_endpoint(&map, "ghe.example.com:9000"),
            "ghe.example.com:9000"
        );
        assert_eq!(lookup_gh_endpoint(&map, "github.com"), "github.com");
    }

    // --- CLI function integration tests ---
    // These require real gh CLI auth. Run with: cargo test cli_via -- --ignored

    #[tokio::test]
    #[ignore]
    async fn test_check_auth_via_cli_github_com() {
        let result = check_auth_via_cli("github.com").await;
        // Will pass if gh is authenticated for github.com
        assert!(result.is_ok(), "gh auth status failed: {:?}", result.err());
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_default_branch_github_com() {
        // Requires gh auth for github.com
        let result = get_default_branch("github.com", "fotoetienne", "gru").await;
        match result {
            Ok(branch) => {
                assert!(!branch.is_empty(), "Default branch should not be empty");
                // fotoetienne/gru uses "main"
                assert_eq!(branch, "main");
            }
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("Failed to") || msg.contains("gh"),
                    "Unexpected error: {}",
                    msg
                );
            }
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_post_comment_via_cli() {
        // Requires write access to a test repo
        let result = post_comment_via_cli(
            "github.com",
            "your-username",
            "your-test-repo",
            1,
            "Test comment from CLI",
        )
        .await;
        assert!(
            result.is_ok(),
            "post_comment_via_cli failed: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_edit_labels_via_cli() {
        // Requires write access to a test repo
        let result = edit_labels_via_cli(
            "github.com",
            "your-username",
            "your-test-repo",
            1,
            &["test-label"],
            &[],
        )
        .await;
        assert!(
            result.is_ok(),
            "edit_labels_via_cli failed: {:?}",
            result.err()
        );
    }

    // --- check_issue_eligibility tests ---

    fn make_labels(names: &[&str]) -> Vec<IssueLabel> {
        names
            .iter()
            .map(|n| IssueLabel {
                name: n.to_string(),
            })
            .collect()
    }

    #[test]
    fn test_eligibility_open_no_labels() {
        let (eligible, reason) = check_issue_eligibility("OPEN", &[]);
        assert!(eligible);
        assert!(reason.is_none());
    }

    #[test]
    fn test_eligibility_open_with_todo_label() {
        let labels = make_labels(&["gru:todo"]);
        let (eligible, _) = check_issue_eligibility("OPEN", &labels);
        assert!(eligible);
    }

    #[test]
    fn test_eligibility_closed_state() {
        let (eligible, reason) = check_issue_eligibility("CLOSED", &[]);
        assert!(!eligible);
        assert!(reason.unwrap().contains("no longer open"));
    }

    #[test]
    fn test_eligibility_unexpected_state() {
        let (eligible, reason) = check_issue_eligibility("MERGED", &[]);
        assert!(!eligible);
        assert!(reason.unwrap().contains("MERGED"));
    }

    #[test]
    fn test_eligibility_in_progress_label() {
        let labels = make_labels(&["gru:in-progress"]);
        let (eligible, reason) = check_issue_eligibility("OPEN", &labels);
        assert!(!eligible);
        assert!(reason.unwrap().contains("gru:in-progress"));
    }

    #[test]
    fn test_eligibility_done_label() {
        let labels = make_labels(&["gru:done"]);
        let (eligible, reason) = check_issue_eligibility("OPEN", &labels);
        assert!(!eligible);
        assert!(reason.unwrap().contains("gru:done"));
    }

    #[test]
    fn test_eligibility_failed_label() {
        let labels = make_labels(&["gru:failed"]);
        let (eligible, reason) = check_issue_eligibility("OPEN", &labels);
        assert!(!eligible);
        assert!(reason.unwrap().contains("gru:failed"));
    }

    #[test]
    fn test_eligibility_blocked_label_overrides_ready_label() {
        let labels = make_labels(&["gru:todo", "gru:blocked"]);
        let (eligible, reason) = check_issue_eligibility("OPEN", &labels);
        assert!(!eligible);
        assert!(reason.unwrap().contains("gru:blocked"));
    }

    #[test]
    fn test_eligibility_waiting_label_overrides_ready_label() {
        let labels = make_labels(&["gru:todo", "gru:waiting"]);
        let (eligible, reason) = check_issue_eligibility("OPEN", &labels);
        assert!(!eligible);
        assert!(reason.unwrap().contains("gru:waiting"));
    }

    #[test]
    fn test_eligibility_mixed_labels_one_ineligible() {
        let labels = make_labels(&["bug", "gru:done", "priority:high"]);
        let (eligible, _) = check_issue_eligibility("OPEN", &labels);
        assert!(!eligible);
    }

    #[test]
    fn test_eligibility_state_checked_before_labels() {
        // Closed + ineligible label: should report state, not label
        let labels = make_labels(&["gru:in-progress"]);
        let (eligible, reason) = check_issue_eligibility("CLOSED", &labels);
        assert!(!eligible);
        assert!(reason.unwrap().contains("no longer open"));
    }

    #[test]
    fn test_sanitize_display_name_normal() {
        assert_eq!(
            sanitize_display_name("Alice Johnson", "alicej"),
            "Alice Johnson"
        );
    }

    #[test]
    fn test_sanitize_display_name_empty_falls_back_to_login() {
        // JSON null from the API becomes an empty string before reaching this function
        assert_eq!(sanitize_display_name("", "alicej"), "alicej");
    }

    #[test]
    fn test_sanitize_display_name_literal_null_string_is_valid() {
        // A user whose display name really is "null" should not be mistaken for absent
        assert_eq!(sanitize_display_name("null", "alicej"), "null");
    }

    #[test]
    fn test_sanitize_display_name_strips_control_chars() {
        // Embedded control characters (e.g., newlines) should be removed
        assert_eq!(
            sanitize_display_name("Evil\nInjection", "bad-actor"),
            "EvilInjection"
        );
    }

    #[test]
    fn test_sanitize_display_name_strips_backticks() {
        // Backticks would break the code-span used in the prompt
        assert_eq!(
            sanitize_display_name("Alice`s Name", "alicej"),
            "Alices Name"
        );
    }

    #[test]
    fn test_sanitize_display_name_truncates_at_100() {
        let long_name = "A".repeat(200);
        let result = sanitize_display_name(&long_name, "u");
        assert_eq!(result.len(), 100);
    }

    #[test]
    fn test_has_any_label_parses_present_label() {
        // Simulate the JSON returned by `gh issue view --json labels`
        #[derive(serde::Deserialize)]
        struct LabelsOnly {
            #[serde(default)]
            labels: Vec<IssueLabel>,
        }
        let json = r#"{"labels":[{"name":"gru:done"},{"name":"bug"}]}"#;
        let info: LabelsOnly = serde_json::from_str(json).unwrap();
        let targets = ["gru:done", "gru:failed"];
        let found = info
            .labels
            .iter()
            .find(|l| targets.contains(&l.name.as_str()));
        assert_eq!(found.unwrap().name, "gru:done");
    }

    #[test]
    fn test_has_any_label_finds_failed() {
        #[derive(serde::Deserialize)]
        struct LabelsOnly {
            #[serde(default)]
            labels: Vec<IssueLabel>,
        }
        let json = r#"{"labels":[{"name":"gru:failed"},{"name":"bug"}]}"#;
        let info: LabelsOnly = serde_json::from_str(json).unwrap();
        let targets = ["gru:done", "gru:failed"];
        let found = info
            .labels
            .iter()
            .find(|l| targets.contains(&l.name.as_str()));
        assert_eq!(found.unwrap().name, "gru:failed");
    }

    #[test]
    fn test_has_any_label_parses_absent_label() {
        #[derive(serde::Deserialize)]
        struct LabelsOnly {
            #[serde(default)]
            labels: Vec<IssueLabel>,
        }
        let json = r#"{"labels":[{"name":"gru:in-progress"},{"name":"bug"}]}"#;
        let info: LabelsOnly = serde_json::from_str(json).unwrap();
        let targets = ["gru:done", "gru:failed"];
        let found = info
            .labels
            .iter()
            .find(|l| targets.contains(&l.name.as_str()));
        assert!(found.is_none());
    }

    #[test]
    fn test_has_any_label_parses_empty_labels() {
        #[derive(serde::Deserialize)]
        struct LabelsOnly {
            #[serde(default)]
            labels: Vec<IssueLabel>,
        }
        let json = r#"{"labels":[]}"#;
        let info: LabelsOnly = serde_json::from_str(json).unwrap();
        let targets = ["gru:done", "gru:failed"];
        let found = info
            .labels
            .iter()
            .find(|l| targets.contains(&l.name.as_str()));
        assert!(found.is_none());
    }

    // --- is_rate_limit_error tests ---

    #[test]
    fn test_is_rate_limit_error_matches() {
        assert!(is_rate_limit_error("API rate limit exceeded"));
        assert!(is_rate_limit_error("rate limit exceeded for user"));
        assert!(is_rate_limit_error("secondary rate-limit hit"));
        assert!(is_rate_limit_error("HTTP 429 Too Many Requests"));
        assert!(is_rate_limit_error("too many requests"));
        // Bare HTTP status code
        assert!(is_rate_limit_error("HTTP 429"));
        assert!(is_rate_limit_error("status: 429"));
    }

    #[test]
    fn test_is_rate_limit_error_case_insensitive() {
        assert!(is_rate_limit_error("RATE LIMIT exceeded"));
        assert!(is_rate_limit_error("Rate Limit"));
        assert!(is_rate_limit_error("TOO MANY REQUESTS"));
    }

    #[test]
    fn test_is_rate_limit_error_non_matching() {
        assert!(!is_rate_limit_error("HTTP 502 Bad Gateway"));
        assert!(!is_rate_limit_error("connection timed out"));
        assert!(!is_rate_limit_error("not found"));
        assert!(!is_rate_limit_error("unauthorized"));
        assert!(!is_rate_limit_error(""));
        // Digits embedded in larger numbers should not match
        assert!(!is_rate_limit_error("request_id=142938"));
        assert!(!is_rate_limit_error("timestamp: 14291234"));
    }

    // --- contains_standalone_429 tests ---

    #[test]
    fn test_contains_standalone_429_matches() {
        assert!(contains_standalone_429("429"));
        assert!(contains_standalone_429("HTTP 429"));
        assert!(contains_standalone_429("status: 429"));
        assert!(contains_standalone_429("error 429 rate"));
        assert!(contains_standalone_429("429 Too Many"));
    }

    #[test]
    fn test_contains_standalone_429_rejects_embedded_digits() {
        assert!(!contains_standalone_429("14291234"));
        assert!(!contains_standalone_429("id=142938"));
        assert!(!contains_standalone_429("4290"));
        assert!(!contains_standalone_429("1429"));
    }

    #[test]
    fn test_contains_standalone_429_edge_cases() {
        assert!(!contains_standalone_429(""));
        assert!(!contains_standalone_429("42"));
        assert!(contains_standalone_429("x429x"));
        assert!(!contains_standalone_429("x4290"));
    }

    #[test]
    fn test_is_rate_limit_error_429_not_embedded_in_numbers() {
        // "429" embedded in a larger number should NOT match
        assert!(!is_rate_limit_error("request-id: 14291"));
        assert!(!is_rate_limit_error("timestamp 1714290000"));
        assert!(!is_rate_limit_error("error code 5429"));
        // But standalone 429 should match
        assert!(is_rate_limit_error("error 429"));
        assert!(is_rate_limit_error("429 rate limited"));
        assert!(is_rate_limit_error("status=429;"));
    }

    #[test]
    fn test_contains_standalone_429() {
        assert!(contains_standalone_429("429"));
        assert!(contains_standalone_429("HTTP 429"));
        assert!(contains_standalone_429("429 error"));
        assert!(contains_standalone_429("status:429"));
        assert!(!contains_standalone_429("1429"));
        assert!(!contains_standalone_429("4290"));
        assert!(!contains_standalone_429("14290"));
        assert!(!contains_standalone_429("42"));
        assert!(!contains_standalone_429(""));
    }

    // --- rate_limit_sleep_plan tests ---

    #[test]
    fn test_sleep_plan_exhausted_short_reset() {
        assert_eq!(
            rate_limit_sleep_plan(0, 1_030, 1_000),
            RateLimitSleep::UntilReset {
                sleep_secs: 30 + RATE_LIMIT_JITTER_SECS,
                reset: 1_030
            }
        );
    }

    #[test]
    fn test_sleep_plan_exhausted_long_reset_is_not_capped() {
        // Regression for #948: a reset 1666s away used to sleep only 60s.
        assert_eq!(
            rate_limit_sleep_plan(0, 2_666, 1_000),
            RateLimitSleep::UntilReset {
                sleep_secs: 1_666 + RATE_LIMIT_JITTER_SECS,
                reset: 2_666
            }
        );
    }

    #[test]
    fn test_sleep_plan_remaining_uses_fallback() {
        assert_eq!(
            rate_limit_sleep_plan(5, 2_666, 1_000),
            RateLimitSleep::SecondaryFallback
        );
    }

    #[test]
    fn test_sleep_plan_implausibly_far_reset_uses_fallback() {
        let now = 1_000;
        let far = now + crate::shared_rate_limit::STALE_THRESHOLD_SECS + 1;
        assert_eq!(
            rate_limit_sleep_plan(0, far, now),
            RateLimitSleep::ResetTooFarFallback
        );
        let edge = now + crate::shared_rate_limit::STALE_THRESHOLD_SECS;
        assert!(matches!(
            rate_limit_sleep_plan(0, edge, now),
            RateLimitSleep::UntilReset { .. }
        ));
    }

    #[test]
    fn test_sleep_plan_reset_past_uses_fallback() {
        assert_eq!(
            rate_limit_sleep_plan(0, 999, 1_000),
            RateLimitSleep::ResetPastFallback
        );
        assert_eq!(
            rate_limit_sleep_plan(0, 1_000, 1_000),
            RateLimitSleep::ResetPastFallback
        );
    }

    // --- select_rate_limit_bucket tests ---

    fn parse_rate_limit(json: &str) -> RateLimitResponse {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn test_select_bucket_core_exhausted() {
        let resp = parse_rate_limit(
            r#"{"resources":{"core":{"limit":5000,"remaining":0,"reset":2000,"used":5000},
                "graphql":{"limit":5000,"remaining":4000,"reset":3000,"used":1000}},
               "rate":{"limit":5000,"remaining":0,"reset":2000,"used":5000}}"#,
        );
        let info = select_rate_limit_bucket(&resp, 1_000, GhCallKind::Unknown).unwrap();
        assert_eq!(info.bucket, RateLimitBucket::Core);
        assert_eq!((info.remaining, info.reset), (0, 2000));
    }

    #[test]
    fn test_select_bucket_graphql_exhausted() {
        let resp = parse_rate_limit(
            r#"{"resources":{"core":{"remaining":4000,"reset":2000},
                "graphql":{"remaining":0,"reset":3000}},
               "rate":{"remaining":4000,"reset":2000}}"#,
        );
        let info = select_rate_limit_bucket(&resp, 1_000, GhCallKind::Unknown).unwrap();
        assert_eq!(info.bucket, RateLimitBucket::Graphql);
        assert_eq!((info.remaining, info.reset), (0, 3000));
    }

    #[test]
    fn test_select_bucket_both_exhausted_picks_latest_reset() {
        // Retry happens only once, so wait for both buckets to recover.
        let resp = parse_rate_limit(
            r#"{"resources":{"core":{"remaining":0,"reset":2500},
                "graphql":{"remaining":0,"reset":1500}}}"#,
        );
        let info = select_rate_limit_bucket(&resp, 1_000, GhCallKind::Unknown).unwrap();
        assert_eq!(info.bucket, RateLimitBucket::Core);
        assert_eq!(info.reset, 2500);
    }

    #[test]
    fn test_select_bucket_past_reset_does_not_hide_future_reset() {
        let resp = parse_rate_limit(
            r#"{"resources":{"core":{"remaining":0,"reset":997},
                "graphql":{"remaining":0,"reset":2500}}}"#,
        );
        let info = select_rate_limit_bucket(&resp, 1_000, GhCallKind::Unknown).unwrap();
        assert_eq!(info.bucket, RateLimitBucket::Graphql);
        assert_eq!(info.reset, 2500);
    }

    #[test]
    fn test_select_bucket_stale_reset_does_not_hide_valid_reset() {
        let now = 1_000;
        let stale = now + crate::shared_rate_limit::STALE_THRESHOLD_SECS + 1;
        let resp = parse_rate_limit(&format!(
            r#"{{"resources":{{"core":{{"remaining":0,"reset":2666}},
                "graphql":{{"remaining":0,"reset":{stale}}}}}}}"#
        ));
        let info = select_rate_limit_bucket(&resp, now, GhCallKind::Unknown).unwrap();
        assert_eq!(info.bucket, RateLimitBucket::Core);
        assert_eq!(info.reset, 2666);
        assert!(matches!(
            rate_limit_sleep_plan(info.remaining, info.reset, now),
            RateLimitSleep::UntilReset { .. }
        ));
    }

    #[test]
    fn test_select_bucket_only_past_reset_exhausted() {
        let resp = parse_rate_limit(
            r#"{"resources":{"core":{"remaining":0,"reset":997},
                "graphql":{"remaining":50,"reset":2500}}}"#,
        );
        let info = select_rate_limit_bucket(&resp, 1_000, GhCallKind::Unknown).unwrap();
        assert_eq!(info.bucket, RateLimitBucket::Core);
        assert_eq!((info.remaining, info.reset), (0, 997));
    }

    #[test]
    fn test_select_bucket_core_only_without_graphql() {
        // Some GHES responses may omit the graphql bucket.
        let resp = parse_rate_limit(
            r#"{"resources":{"core":{"remaining":0,"reset":2000}},
               "rate":{"remaining":0,"reset":2000}}"#,
        );
        let info = select_rate_limit_bucket(&resp, 1_000, GhCallKind::Unknown).unwrap();
        assert_eq!(info.bucket, RateLimitBucket::Core);
        assert_eq!(info.reset, 2000);
    }

    #[test]
    fn test_select_bucket_parses_full_gh_response() {
        let resp = parse_rate_limit(
            r#"{"resources":{
                "core":{"limit":5000,"used":5000,"remaining":0,"reset":2666,"resource":"core"},
                "search":{"limit":30,"used":0,"remaining":30,"reset":1060,"resource":"search"},
                "graphql":{"limit":5000,"used":12,"remaining":4988,"reset":3000,"resource":"graphql"},
                "integration_manifest":{"limit":5000,"used":0,"remaining":5000,"reset":4600,"resource":"integration_manifest"},
                "code_search":{"limit":10,"used":0,"remaining":10,"reset":1060,"resource":"code_search"}},
               "rate":{"limit":5000,"used":5000,"remaining":0,"reset":2666,"resource":"core"}}"#,
        );
        let info = select_rate_limit_bucket(&resp, 1_000, GhCallKind::Unknown).unwrap();
        assert_eq!(info.bucket, RateLimitBucket::Core);
        assert_eq!((info.remaining, info.reset), (0, 2666));
    }

    #[test]
    fn test_select_bucket_none_exhausted_returns_core() {
        let resp = parse_rate_limit(
            r#"{"resources":{"core":{"remaining":10,"reset":2500},
                "graphql":{"remaining":20,"reset":1500}}}"#,
        );
        let info = select_rate_limit_bucket(&resp, 1_000, GhCallKind::Unknown).unwrap();
        assert_eq!(info.bucket, RateLimitBucket::Core);
        assert_eq!(info.remaining, 10);
    }

    #[test]
    fn test_select_bucket_falls_back_to_top_level_rate() {
        let resp = parse_rate_limit(r#"{"rate":{"remaining":0,"reset":2000}}"#);
        let info = select_rate_limit_bucket(&resp, 1_000, GhCallKind::Unknown).unwrap();
        assert_eq!(info.bucket, RateLimitBucket::Core);
        assert_eq!((info.remaining, info.reset), (0, 2000));
    }

    #[test]
    fn test_select_bucket_empty_response() {
        let resp = parse_rate_limit(r#"{}"#);
        assert!(select_rate_limit_bucket(&resp, 1_000, GhCallKind::Unknown).is_none());
    }

    #[test]
    fn test_gh_call_kind() {
        assert_eq!(
            gh_call_kind(&["api", "graphql", "-f", "query=x"]),
            GhCallKind::Graphql
        );
        assert_eq!(
            gh_call_kind(&["api", "repos/o/r/pulls/1"]),
            GhCallKind::Rest
        );
        assert_eq!(gh_call_kind(&["pr", "view", "1"]), GhCallKind::Unknown);
        assert_eq!(gh_call_kind(&[]), GhCallKind::Unknown);
    }

    #[test]
    fn test_select_bucket_rest_call_uses_core_even_if_graphql_exhausted() {
        // REST secondary limit while GraphQL happens to be exhausted: must
        // report core (remaining > 0) so the 60s secondary fallback applies.
        let resp = parse_rate_limit(
            r#"{"resources":{"core":{"remaining":4000,"reset":2000},
                "graphql":{"remaining":0,"reset":3000}}}"#,
        );
        let info = select_rate_limit_bucket(&resp, 1_000, GhCallKind::Rest).unwrap();
        assert_eq!(info.bucket, RateLimitBucket::Core);
        assert_eq!(info.remaining, 4000);
    }

    #[test]
    fn test_select_bucket_graphql_call_uses_graphql() {
        let resp = parse_rate_limit(
            r#"{"resources":{"core":{"remaining":0,"reset":2000},
                "graphql":{"remaining":10,"reset":3000}}}"#,
        );
        let info = select_rate_limit_bucket(&resp, 1_000, GhCallKind::Graphql).unwrap();
        assert_eq!(info.bucket, RateLimitBucket::Graphql);
        assert_eq!(info.remaining, 10);

        // No graphql bucket (some GHES): no info, so the caller falls back.
        let resp = parse_rate_limit(r#"{"rate":{"remaining":0,"reset":2000}}"#);
        assert!(select_rate_limit_bucket(&resp, 1_000, GhCallKind::Graphql).is_none());
    }

    #[test]
    fn test_rate_limit_describe_names_both_buckets() {
        let resp =
            parse_rate_limit(r#"{"resources":{"core":{"remaining":0,"reset":997}},"rate":null}"#);
        assert_eq!(
            resp.describe(),
            "core remaining=0 reset=997, graphql unavailable"
        );
    }

    // --- GhRetryEnv shared-gate tests ---

    #[tokio::test]
    async fn test_graphql_call_skips_core_shared_gate_and_keeps_signal() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let reset = wall_now() + 1_666;
        crate::shared_rate_limit::write_rate_limit_until("github.com", reset);

        let args = ["api", "graphql", "-f", "query=x"];
        let mut env = GhRetryEnv {
            host: "github.com",
            args: &args,
        };
        // Returns at once instead of sleeping ~28 minutes.
        let outcome = tokio::time::timeout(Duration::from_secs(5), env.wait_shared_rate_limit())
            .await
            .expect("graphql call must not wait on the core signal");
        assert_eq!(outcome, SleepOutcome::Elapsed);

        env.on_success();
        assert_eq!(
            crate::shared_rate_limit::read_rate_limit_until("github.com"),
            Some(reset),
            "graphql success must not clear an active core signal"
        );
    }

    #[test]
    fn test_unknown_call_success_keeps_core_signal() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let reset = wall_now() + 1_666;
        crate::shared_rate_limit::write_rate_limit_until("github.com", reset);

        let args = ["pr", "view", "1", "--json", "state"];
        let mut env = GhRetryEnv {
            host: "github.com",
            args: &args,
        };
        env.on_success();
        assert_eq!(
            crate::shared_rate_limit::read_rate_limit_until("github.com"),
            Some(reset),
            "a gh pr/issue success must not clear an active core signal"
        );
    }

    #[test]
    fn test_rest_call_success_clears_shared_signal() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        crate::shared_rate_limit::write_rate_limit_until("github.com", wall_now() + 600);

        let args = ["api", "repos/o/r/pulls/1"];
        let mut env = GhRetryEnv {
            host: "github.com",
            args: &args,
        };
        env.on_success();
        assert_eq!(
            crate::shared_rate_limit::read_rate_limit_until("github.com"),
            None
        );
    }

    // --- apply_rate_limit_lookup tests ---

    fn wall_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn lookup(bucket: RateLimitBucket, remaining: u64, reset: u64, now: u64) -> RateLimitLookup {
        let info = RateLimitInfo {
            bucket,
            remaining,
            reset,
        };
        RateLimitLookup {
            info,
            now,
            summary: String::new(),
            core: (bucket == RateLimitBucket::Core).then_some(info),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_apply_lookup_graphql_selected_still_publishes_core_reset() {
        // Both buckets exhausted; GraphQL (later reset) drives the local
        // sleep, but REST peers must still see the core reset.
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let signal = ShutdownSignal::new();
        let now = wall_now();
        let core_reset = now + 600;
        let graphql_reset = now + 1_666;
        let mut l = lookup(RateLimitBucket::Graphql, 0, graphql_reset, now);
        l.core = Some(RateLimitInfo {
            bucket: RateLimitBucket::Core,
            remaining: 0,
            reset: core_reset,
        });

        let start = tokio::time::Instant::now();
        let outcome = apply_rate_limit_lookup("github.com", Some(l), &signal).await;
        assert_eq!(outcome, SleepOutcome::Elapsed);
        assert_eq!(
            start.elapsed(),
            Duration::from_secs(1_666 + RATE_LIMIT_JITTER_SECS)
        );
        assert_eq!(
            crate::shared_rate_limit::read_rate_limit_until("github.com"),
            Some(core_reset)
        );
    }

    #[test]
    fn test_core_peer_reset() {
        let core = |remaining, reset| {
            Some(RateLimitInfo {
                bucket: RateLimitBucket::Core,
                remaining,
                reset,
            })
        };
        assert_eq!(core_peer_reset(core(0, 1_600), 1_000), Some(1_600));
        assert_eq!(core_peer_reset(core(5, 1_600), 1_000), None);
        assert_eq!(core_peer_reset(core(0, 900), 1_000), None);
        let stale = 1_000 + crate::shared_rate_limit::STALE_THRESHOLD_SECS + 1;
        assert_eq!(core_peer_reset(core(0, stale), 1_000), None);
        assert_eq!(core_peer_reset(None, 1_000), None);
    }

    #[tokio::test(start_paused = true)]
    async fn test_apply_lookup_core_exhausted_sleeps_until_reset_and_signals_peers() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let signal = ShutdownSignal::new();
        let now = wall_now();
        let reset = now + 1_666;

        let start = tokio::time::Instant::now();
        let outcome = apply_rate_limit_lookup(
            "github.com",
            Some(lookup(RateLimitBucket::Core, 0, reset, now)),
            &signal,
        )
        .await;
        assert_eq!(outcome, SleepOutcome::Elapsed);
        assert_eq!(
            start.elapsed(),
            Duration::from_secs(1_666 + RATE_LIMIT_JITTER_SECS)
        );
        assert_eq!(
            crate::shared_rate_limit::read_rate_limit_until("github.com"),
            Some(reset)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_apply_lookup_graphql_exhausted_sleeps_without_signalling_peers() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let signal = ShutdownSignal::new();
        let now = wall_now();

        let start = tokio::time::Instant::now();
        let outcome = apply_rate_limit_lookup(
            "github.com",
            Some(lookup(RateLimitBucket::Graphql, 0, now + 900, now)),
            &signal,
        )
        .await;
        assert_eq!(outcome, SleepOutcome::Elapsed);
        assert_eq!(
            start.elapsed(),
            Duration::from_secs(900 + RATE_LIMIT_JITTER_SECS)
        );
        assert_eq!(
            crate::shared_rate_limit::read_rate_limit_until("github.com"),
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_apply_lookup_secondary_limit_uses_fallback_without_signal() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let signal = ShutdownSignal::new();
        let now = wall_now();

        let start = tokio::time::Instant::now();
        let outcome = apply_rate_limit_lookup(
            "github.com",
            Some(lookup(RateLimitBucket::Core, 42, now + 1_666, now)),
            &signal,
        )
        .await;
        assert_eq!(outcome, SleepOutcome::Elapsed);
        assert_eq!(
            start.elapsed(),
            Duration::from_secs(RATE_LIMIT_FALLBACK_SLEEP_SECS)
        );
        assert_eq!(
            crate::shared_rate_limit::read_rate_limit_until("github.com"),
            None
        );
    }

    // --- sleep_until_rate_limit_reset shutdown tests ---

    #[tokio::test(start_paused = true)]
    async fn test_rate_limit_sleep_skipped_after_shutdown() {
        // With shutdown already requested, the helper returns Cancelled right
        // away, without querying `gh api rate_limit` or sleeping, so
        // gh_api_with_retry returns the rate-limited output instead of retrying.
        let signal = ShutdownSignal::new();
        signal.trigger();
        let start = tokio::time::Instant::now();
        let outcome =
            sleep_until_rate_limit_reset_with("github.com", GhCallKind::Rest, &signal).await;
        assert_eq!(outcome, SleepOutcome::Cancelled);
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    // --- unless_shutdown tests ---

    #[tokio::test]
    async fn test_unless_shutdown_runs_future_when_not_triggered() {
        let signal = ShutdownSignal::new();
        assert_eq!(unless_shutdown(&signal, async { 7 }).await.unwrap(), 7);
    }

    #[tokio::test]
    async fn test_unless_shutdown_never_polls_future_when_triggered() {
        let signal = ShutdownSignal::new();
        signal.trigger();
        let polled = std::sync::atomic::AtomicBool::new(false);
        let res = unless_shutdown(&signal, async {
            polled.store(true, std::sync::atomic::Ordering::SeqCst);
        })
        .await;
        assert!(res.is_err());
        assert!(!polled.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_unless_shutdown_does_not_spawn_when_triggered() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("spawned");
        let signal = ShutdownSignal::new();
        signal.trigger();
        let mut cmd = Command::new("touch");
        cmd.arg(&marker).kill_on_drop(true);
        let res = unless_shutdown(&signal, async move { cmd.output().await }).await;
        assert!(res.is_err());
        // Give a wrongly-spawned process time to run before checking.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!marker.exists(), "process was spawned after shutdown");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_unless_shutdown_kills_in_flight_process() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        let signal = std::sync::Arc::new(ShutdownSignal::new());

        // `exec` so the recorded PID is the long-running process itself.
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("echo $$ > '{}'; exec sleep 30", pid_file.display()))
            .kill_on_drop(true);

        let trigger = {
            let signal = signal.clone();
            let pid_file = pid_file.clone();
            tokio::spawn(async move {
                // Trigger only once the child is running.
                while !pid_file.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                signal.trigger();
            })
        };

        let start = std::time::Instant::now();
        let res = unless_shutdown(&signal, async move { cmd.output().await }).await;
        assert!(res.is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
        trigger.await.unwrap();

        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // The child must be gone (killed and reaped), or at worst a zombie
        // awaiting tokio's background reaper — not still running `sleep`.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let ps = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let stat = String::from_utf8_lossy(&ps.stdout).trim().to_string();
            if stat.is_empty() || stat.starts_with('Z') {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "child {pid} still running after shutdown (stat={stat})"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // --- retry_gh_call shutdown tests ---

    /// Scripted [`RetryEnv`]: `run` pops results in order, and each sleep
    /// returns the outcome the test chose (Cancelled = shutdown arrived).
    #[cfg(unix)]
    struct FakeRetryEnv {
        outputs: std::collections::VecDeque<Output>,
        runs: usize,
        shared_wait: SleepOutcome,
        rate_limit_sleep: SleepOutcome,
        backoff_sleep: SleepOutcome,
        successes: usize,
    }

    #[cfg(unix)]
    impl FakeRetryEnv {
        fn new(outputs: Vec<Output>) -> Self {
            Self {
                outputs: outputs.into(),
                runs: 0,
                shared_wait: SleepOutcome::Elapsed,
                rate_limit_sleep: SleepOutcome::Elapsed,
                backoff_sleep: SleepOutcome::Elapsed,
                successes: 0,
            }
        }
    }

    #[cfg(unix)]
    impl RetryEnv for FakeRetryEnv {
        async fn wait_shared_rate_limit(&mut self) -> SleepOutcome {
            self.shared_wait
        }
        async fn run(&mut self) -> Result<Output> {
            self.runs += 1;
            self.outputs
                .pop_front()
                .ok_or_else(|| anyhow!("unexpected extra gh call"))
        }
        async fn sleep_rate_limit(&mut self) -> SleepOutcome {
            self.rate_limit_sleep
        }
        async fn sleep_backoff(&mut self, _delay: Duration) -> SleepOutcome {
            self.backoff_sleep
        }
        fn on_success(&mut self) {
            self.successes += 1;
        }
    }

    #[cfg(unix)]
    fn fake_output(code: i32, stderr: &str) -> Output {
        use std::os::unix::process::ExitStatusExt;
        Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_retry_per_attempt_timeout_is_retried_as_transient() {
        let mut env = FakeRetryEnv::new(vec![timeout_output(30), fake_output(0, "")]);
        let out = retry_gh_call(&mut env, "api x", 3).await.unwrap();
        assert!(out.status.success());
        assert_eq!(env.runs, 2, "timeout must be retried, not bailed on");
    }

    #[test]
    fn test_timeout_output_is_retryable() {
        let out = timeout_output(30);
        assert!(!out.status.success());
        assert!(is_retryable_error(&String::from_utf8_lossy(&out.stderr)));
    }

    #[test]
    fn test_truncated_args_display_truncates_long_args() {
        let long = "q".repeat(200);
        let shown = truncated_args_display(&["api", "graphql", &long]);
        assert_eq!(shown, format!("api graphql {}", "q".repeat(80)));
        // Multi-byte chars: never split a code point.
        let multi = "é".repeat(100);
        let shown = truncated_args_display(&[&multi]);
        assert!(shown.len() <= 80 && shown.chars().all(|c| c == 'é'));
    }

    #[cfg(unix)]
    #[test]
    fn test_fake_gh_child_home_is_isolated() {
        if crate::github::fake_gh::run_in_child(
            "github::tests::test_fake_gh_child_home_is_isolated",
            &[],
        )
        .is_some()
        {
            return;
        }
        let home = std::env::var("HOME").expect("HOME must be set in child");
        let path = std::env::var("PATH").unwrap();
        assert_eq!(home, path, "HOME must be the fixture dir");
        assert_eq!(dirs::home_dir().unwrap(), std::path::PathBuf::from(&home));
    }

    #[cfg(unix)]
    #[test]
    fn test_run_gh_with_retry_returns_stdout() {
        if crate::github::fake_gh::run_in_child(
            "github::tests::test_run_gh_with_retry_returns_stdout",
            &[],
        )
        .is_some()
        {
            return;
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let out = rt
            .block_on(run_gh_with_retry("github.com", &["api", "user"]))
            .unwrap();
        assert_eq!(out.trim(), "gru-bot");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_retry_rate_limit_retries_once_when_not_cancelled() {
        let mut env = FakeRetryEnv::new(vec![
            fake_output(1, "HTTP 403: API rate limit exceeded"),
            fake_output(0, ""),
        ]);
        let out = retry_gh_call(&mut env, "api x", 3).await.unwrap();
        assert!(out.status.success());
        assert_eq!(env.runs, 2);
        assert_eq!(env.successes, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_retry_rate_limit_cancelled_returns_failure_without_retry() {
        let mut env = FakeRetryEnv::new(vec![
            fake_output(1, "HTTP 403: API rate limit exceeded"),
            fake_output(0, ""),
        ]);
        env.rate_limit_sleep = SleepOutcome::Cancelled;
        let out = retry_gh_call(&mut env, "api x", 3).await.unwrap();
        // The original rate-limited failure is returned unchanged.
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "HTTP 403: API rate limit exceeded"
        );
        assert_eq!(env.runs, 1, "must not retry after shutdown");
        assert_eq!(env.successes, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_retry_backoff_cancelled_returns_failure_without_retry() {
        let mut env = FakeRetryEnv::new(vec![
            fake_output(1, "HTTP 502 Bad Gateway"),
            fake_output(0, ""),
        ]);
        env.backoff_sleep = SleepOutcome::Cancelled;
        let out = retry_gh_call(&mut env, "api x", 3).await.unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(String::from_utf8_lossy(&out.stderr), "HTTP 502 Bad Gateway");
        assert_eq!(env.runs, 1, "must not retry after shutdown");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_return_immediately_policy_skips_rate_limit_sleep() {
        let mut env = FakeRetryEnv::new(vec![
            fake_output(1, "HTTP 403: API rate limit exceeded"),
            fake_output(0, ""),
        ]);
        env.rate_limit_sleep = SleepOutcome::Cancelled;
        let out = retry_gh_call_with(&mut env, "api x", 3, RateLimitPolicy::ReturnImmediately)
            .await
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(env.runs, 1, "rate limit must return without retrying");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_return_immediately_policy_still_retries_transient() {
        let mut env = FakeRetryEnv::new(vec![
            fake_output(1, "HTTP 502 Bad Gateway"),
            fake_output(0, ""),
        ]);
        let out = retry_gh_call_with(&mut env, "api x", 3, RateLimitPolicy::ReturnImmediately)
            .await
            .unwrap();
        assert!(out.status.success());
        assert_eq!(env.runs, 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_retry_shared_wait_cancelled_skips_call() {
        let mut env = FakeRetryEnv::new(vec![fake_output(0, "")]);
        env.shared_wait = SleepOutcome::Cancelled;
        let err = retry_gh_call(&mut env, "api x", 3).await.unwrap_err();
        assert!(err.to_string().contains("Shutdown requested"), "{err}");
        assert_eq!(env.runs, 0, "no gh call after shutdown");
    }

    // --- RateLimitResponse deserialization test ---

    #[test]
    fn test_rate_limit_response_deserialize() {
        let json = r#"{"rate": {"limit": 5000, "remaining": 0, "reset": 1700000000}}"#;
        let parsed: RateLimitResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.rate.unwrap().reset, 1700000000);
        assert_eq!(parsed.rate.unwrap().remaining, 0);
    }

    #[test]
    fn test_rate_limit_response_deserialize_with_remaining() {
        let json = r#"{"rate": {"limit": 5000, "remaining": 4200, "reset": 1700003600}}"#;
        let parsed: RateLimitResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.rate.unwrap().remaining, 4200);
        assert_eq!(parsed.rate.unwrap().reset, 1700003600);
    }

    #[tokio::test]
    #[ignore]
    async fn test_create_label_via_cli() {
        // Requires write access to a test repo
        let result = create_label_via_cli(
            "github.com",
            "your-username",
            "your-test-repo",
            "test-cli-label",
            "0E8A16",
            "Test label created via CLI",
        )
        .await;
        assert!(
            result.is_ok(),
            "create_label_via_cli failed: {:?}",
            result.err()
        );
    }

    // --- is_retryable_error tests ---

    #[test]
    fn test_is_retryable_error_http_status_codes() {
        assert!(is_retryable_error("HTTP 502 Bad Gateway"));
        assert!(is_retryable_error("error: 503 Service Unavailable"));
        assert!(is_retryable_error("status: 504 Gateway Timeout"));
        // 429 is a rate limit error, handled separately
        assert!(!is_retryable_error("HTTP 429 Too Many Requests"));
    }

    #[test]
    fn test_is_retryable_error_network_errors() {
        assert!(is_retryable_error("connection timed out"));
        assert!(is_retryable_error("ETIMEDOUT"));
        assert!(is_retryable_error("connection reset by peer"));
        assert!(is_retryable_error("ECONNRESET"));
        assert!(is_retryable_error("connection refused"));
        assert!(is_retryable_error("ECONNREFUSED"));
        assert!(is_retryable_error("network unreachable"));
    }

    #[test]
    fn test_is_retryable_error_dns_errors() {
        assert!(is_retryable_error("could not resolve host"));
        assert!(is_retryable_error("name resolution failed"));
    }

    #[test]
    fn test_is_retryable_error_server_errors() {
        assert!(is_retryable_error("Internal Server Error"));
        assert!(is_retryable_error("Service Unavailable"));
        assert!(is_retryable_error("Bad Gateway"));
        assert!(is_retryable_error("Gateway Timeout"));
    }

    #[test]
    fn test_is_retryable_error_generic_transient() {
        assert!(is_retryable_error("temporary failure"));
        assert!(is_retryable_error("please try again later"));
        // Rate limit errors are handled separately, not retryable via backoff
        assert!(!is_retryable_error("rate limit exceeded"));
        assert!(!is_retryable_error("rate-limit"));
    }

    #[test]
    fn test_is_retryable_error_non_retryable() {
        assert!(!is_retryable_error("not found"));
        assert!(!is_retryable_error("HTTP 404"));
        assert!(!is_retryable_error("unauthorized"));
        assert!(!is_retryable_error("HTTP 401"));
        assert!(!is_retryable_error("forbidden"));
        assert!(!is_retryable_error("HTTP 403"));
        assert!(!is_retryable_error("bad request"));
        assert!(!is_retryable_error("HTTP 400"));
        assert!(!is_retryable_error("invalid token"));
        assert!(!is_retryable_error("permission denied"));
    }

    #[test]
    fn test_is_retryable_error_case_insensitive() {
        assert!(is_retryable_error("TIMEOUT"));
        assert!(is_retryable_error("Timeout"));
        assert!(is_retryable_error("SERVICE UNAVAILABLE"));
    }

    // --- calculate_retry_delay tests ---

    #[test]
    fn test_retry_delay_progression() {
        assert_eq!(calculate_retry_delay(1), 2);
        assert_eq!(calculate_retry_delay(2), 4);
        assert_eq!(calculate_retry_delay(3), 8);
        assert_eq!(calculate_retry_delay(4), 16);
        assert_eq!(calculate_retry_delay(5), 32);
    }

    #[test]
    fn test_retry_delay_caps_at_max() {
        assert_eq!(calculate_retry_delay(6), MAX_DELAY_SECS);
        assert_eq!(calculate_retry_delay(7), MAX_DELAY_SECS);
        assert_eq!(calculate_retry_delay(10), MAX_DELAY_SECS);
    }

    // --- priority_sort_key tests ---

    #[test]
    fn test_priority_sort_key_critical() {
        assert_eq!(priority_sort_key(&make_labels(&["priority:critical"])), 0);
    }

    #[test]
    fn test_priority_sort_key_high() {
        assert_eq!(priority_sort_key(&make_labels(&["priority:high"])), 1);
    }

    #[test]
    fn test_priority_sort_key_medium() {
        assert_eq!(priority_sort_key(&make_labels(&["priority:medium"])), 2);
    }

    #[test]
    fn test_priority_sort_key_unlabeled() {
        assert_eq!(priority_sort_key(&[]), 3);
    }

    #[test]
    fn test_priority_sort_key_low() {
        assert_eq!(priority_sort_key(&make_labels(&["priority:low"])), 4);
    }

    #[test]
    fn test_priority_sort_key_non_priority_labels_treated_as_unlabeled() {
        assert_eq!(priority_sort_key(&make_labels(&["bug", "enhancement"])), 3);
    }

    #[test]
    fn test_priority_sort_key_mixed_labels_picks_priority() {
        assert_eq!(
            priority_sort_key(&make_labels(&["bug", "priority:high", "enhancement"])),
            1
        );
    }

    #[test]
    fn test_priority_sort_key_multiple_labels_highest_wins() {
        // If multiple priority labels exist, the highest priority wins
        assert_eq!(
            priority_sort_key(&make_labels(&["priority:low", "priority:critical"])),
            0
        );
    }

    #[test]
    fn test_candidate_issues_sort_by_priority() {
        let mut candidates = [
            CandidateIssue {
                number: 1,
                body: None,
                labels: make_labels(&["priority:low"]),
            },
            CandidateIssue {
                number: 2,
                body: None,
                labels: vec![],
            },
            CandidateIssue {
                number: 3,
                body: None,
                labels: make_labels(&["priority:critical"]),
            },
            CandidateIssue {
                number: 4,
                body: None,
                labels: make_labels(&["priority:high"]),
            },
        ];

        candidates.sort_by_key(|c| priority_sort_key(&c.labels));

        let order: Vec<u64> = candidates.iter().map(|c| c.number).collect();
        assert_eq!(order, vec![3, 4, 2, 1]);
    }

    #[test]
    fn test_stable_sort_preserves_order_within_tier() {
        let mut candidates = [
            CandidateIssue {
                number: 10,
                body: None,
                labels: make_labels(&["priority:high"]),
            },
            CandidateIssue {
                number: 20,
                body: None,
                labels: make_labels(&["priority:high"]),
            },
            CandidateIssue {
                number: 30,
                body: None,
                labels: make_labels(&["priority:high"]),
            },
        ];

        candidates.sort_by_key(|c| priority_sort_key(&c.labels));

        let order: Vec<u64> = candidates.iter().map(|c| c.number).collect();
        // Stable sort preserves original order within same priority tier
        assert_eq!(order, vec![10, 20, 30]);
    }

    // --- parse_in_progress_issues tests ---

    #[test]
    fn test_parse_in_progress_issues_empty() {
        let result = parse_in_progress_issues("[]", "owner", "repo", 100).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_in_progress_issues_single() {
        let json = r#"[{"number":42,"updatedAt":"2024-01-15T10:30:00Z"}]"#;
        let result = parse_in_progress_issues(json, "owner", "repo", 100).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].number, 42);
        assert_eq!(
            result[0].updated_at,
            "2024-01-15T10:30:00Z"
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        );
    }

    #[test]
    fn test_parse_in_progress_issues_multiple() {
        let json = r#"[
            {"number":1,"updatedAt":"2024-01-01T00:00:00Z"},
            {"number":2,"updatedAt":"2024-01-02T00:00:00Z"}
        ]"#;
        let result = parse_in_progress_issues(json, "owner", "repo", 100).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].number, 1);
        assert_eq!(result[1].number, 2);
    }

    #[test]
    fn test_parse_in_progress_issues_invalid_json() {
        let err = parse_in_progress_issues("not json", "owner", "repo", 100).unwrap_err();
        assert!(err
            .to_string()
            .contains("Failed to parse gh issue list (in-progress) JSON output"));
    }

    #[test]
    fn test_parse_in_progress_issues_at_limit_logs_warning() {
        // Build a JSON array of exactly LIMIT items; the function should succeed
        // (the warning is logged, not returned as an error).
        let limit = 3usize;
        let rows: Vec<String> = (1..=limit)
            .map(|n| format!(r#"{{"number":{},"updatedAt":"2024-01-01T00:00:00Z"}}"#, n))
            .collect();
        let json = format!("[{}]", rows.join(","));
        let result = parse_in_progress_issues(&json, "owner", "repo", limit).unwrap();
        assert_eq!(result.len(), limit);
    }

    #[test]
    fn test_parse_in_progress_issues_below_limit_no_warning() {
        let json = r#"[{"number":7,"updatedAt":"2024-06-01T12:00:00Z"}]"#;
        // limit=100, only 1 item — no truncation
        let result = parse_in_progress_issues(json, "owner", "repo", 100).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].number, 7);
    }
}

/// A scripted `gh` for tests of code that shells out to it.
///
/// A test calls [`fake_gh::run_in_child`] first. In the parent it re-runs
/// that one test in a child process whose PATH holds only the fake (so
/// concurrent tests never see it) and returns the `gh` calls the child made;
/// in the child it returns `None` and the test body runs.
#[cfg(all(test, unix))]
pub(crate) mod fake_gh {
    const LOG_VAR: &str = "GRU_FAKE_GH_LOG";

    /// Fake for PR `o/r#$FAKE_PR` at head `abc` on `main`. The PR is opted
    /// in (`gru:auto-merge`, unless `FAKE_OPT_IN=no`) and has GitHub
    /// auto-merge enabled. `FAKE_FILES`
    /// is the changed-files output (or `fail`); `FAKE_POLICY=fail` and
    /// `FAKE_CANCEL=fail` (or `fail_once`: only the first) make those calls fail, and `FAKE_GRAPHQL=fail` the
    /// merge-state and PR-gate queries (as on a GHES without GraphQL: the gate
    /// query reports `HTTP 404: Not Found`). `FAKE_MERGE_STATE`
    /// (and `FAKE_MERGE_STATE_2` for later reads) and `FAKE_MERGE_QUEUE=yes`
    /// script the `mergeStateStatus` query. `FAKE_REVIEW_COMMENTS` is the
    /// JSON list of each review's inline comments (or `fail`). `FAKE_REVIEW_REQUESTS`
    /// and `FAKE_REVIEW_TIMELINE` are the GraphQL nodes of the pending-reviews
    /// query (or its REST output with `FAKE_GRAPHQL=fail`), and
    /// `FAKE_TIMELINE_MORE=true` marks that GraphQL timeline page as truncated,
    /// and `FAKE_REST_TIMELINE` overrides the REST timeline output.
    /// `FAKE_COMMENTS` the PR's comments. `FAKE_COMMENT_COUNT` is the live
    /// comment count (the snapshot always reports 0). `FAKE_READY=yes` answers the
    /// merge-readiness query with an approved PR that has no checks. `FAKE_THREADS`
    /// is the GraphQL nodes of the PR's review threads (or `fail`; `FAKE_THREADS_2` adds a second page), and `FAKE_THREAD_COMMENTS`
    /// (and `_2`) those of the query for their comments. Threads are ones `main`
    /// requires to be resolved; `FAKE_RULES=fail` (or `hang`) makes reading that rule fail, and
    /// `FAKE_AUTO_MERGE=off` turns the repo's auto-merge off. No repo has a merge policy.
    /// `FAKE_LABEL` is one more label on the PR, for the PR-gate and snapshot queries.
    /// `FAKE_ISSUE` is the JSON `gh issue view` prints. `FAKE_CI=fail` gives every
    /// commit a failed check, `fail_first` only the first one asked about, and with
    /// `pending` checks never finish. With `refused`, one check failed and GitHub
    /// refused to start another over billing; with `refused_early`, a third one
    /// never finishes. `FAKE_ANNOTATIONS=fail` makes reading
    /// the reason fail.
    /// `FAKE_WORKFLOW_RUNS` is the output of listing a commit's workflow runs (or `fail`).
    /// Calls are logged `\036`-separated; anything unmatched succeeds empty.
    const SCRIPT: &str = r#"#!/bin/sh
printf '%s\036' "$*" >> "$GRU_FAKE_GH_LOG"
# Two pages of threads if `FAKE_THREADS_2` is set.
threads='{"pageInfo":{"hasNextPage":false},"nodes":['"$FAKE_THREADS"']}'
if [ -n "$FAKE_THREADS_2" ]; then
    threads='{"pageInfo":{"hasNextPage":true,"endCursor":"CURSOR"},"nodes":['"$FAKE_THREADS"']}'
    case "$*" in
        *'after: "CURSOR"'*) threads='{"pageInfo":{"hasNextPage":false},"nodes":['"$FAKE_THREADS_2"']}' ;;
    esac
fi
case "$*" in
    *CheckRun*' sha='*)
        all="$*"
        sha="${all##* sha=}"
        [ -f "$GRU_FAKE_GH_LOG.sha" ] || echo "$sha" > "$GRU_FAKE_GH_LOG.sha"
        read -r first < "$GRU_FAKE_GH_LOG.sha"
        status=COMPLETED
        [ "$FAKE_CI" = pending ] && status=IN_PROGRESS
        result=SUCCESS
        more=''
        if [ "$FAKE_CI" = refused ]; then
            result=FAILURE
            more='{"__typename":"CheckRun","databaseId":4,"name":"lint","status":"COMPLETED","conclusion":"FAILURE","title":"lint ran"},'
        fi
        if [ "$FAKE_CI" = refused_early ]; then
            result=FAILURE
            more='{"__typename":"CheckRun","databaseId":4,"name":"lint","status":"IN_PROGRESS"},'
        fi
        if [ "$FAKE_CI" = fail ] || [ "$sha" = "$first" ]; then result=FAILURE; fi
        printf '%s\n' '{"data":{"repository":{"object":{"__typename":"Commit","statusCheckRollup":{"contexts":{"pageInfo":{"hasNextPage":false},"nodes":['"$more"'{"__typename":"CheckRun","databaseId":5,"name":"test","status":"'"$status"'","conclusion":"'"$result"'","title":"tests ran"}]}}}}}}' ;;
    *check-runs/*/annotations*)
        [ "$FAKE_ANNOTATIONS" = fail ] && exit 1
        case "$FAKE_CI $*" in
            refused*check-runs/5/*) printf '%s\n' '[{"path":".github","annotation_level":"failure","message":"The job was not started because recent account payments have failed or your spending limit needs to be increased."}]' ;;
            *) printf '%s\n' '[{"path":"a.rs","annotation_level":"failure","message":"Process completed with exit code 1."}]' ;;
        esac ;;
    "pr view"*headRefOid,state,updatedAt*) echo 'abc OPEN 2026-01-01T00:00:00Z' ;;
    "pr list"*)
        printf '%s\n' '[{"number":'"$FAKE_PR"',"labels":[{"name":"gru:auto-merge"}],"headRefName":"b","headRefOid":"abc","baseRefName":"main"}]' ;;
    *PrPendingReviews*)
        if [ "$FAKE_GRAPHQL" = fail ]; then
            echo 'HTTP 404: Not Found' >&2
            exit 1
        fi
        printf '%s\n' '{"data":{"repository":{"pullRequest":{"reviewRequests":{"nodes":['"$FAKE_REVIEW_REQUESTS"']},"timelineItems":{"pageInfo":{"hasPreviousPage":'"${FAKE_TIMELINE_MORE:-false}"'},"nodes":['"$FAKE_REVIEW_TIMELINE"']}}}}}' ;;
    *isDraft*)
        if [ "$FAKE_READY" = yes ]; then
            printf '%s\n' '{"data":{"repository":{"pullRequest":{"isDraft":false,"mergeable":"MERGEABLE","headRefOid":"abc","author":{"login":"gru-bot"},"labels":{"nodes":[{"name":"gru:auto-merge"}],"pageInfo":{"hasNextPage":false}},"reviews":{"nodes":[{"state":"APPROVED","authorAssociation":"OWNER","author":{"login":"alice"}}],"pageInfo":{"hasNextPage":false}},"commits":{"nodes":[{"commit":{"statusCheckRollup":null}}]}}}}}'
        fi ;;
    *actions/runs*)
        if [ "$FAKE_WORKFLOW_RUNS" = fail ]; then
            echo 'gh: Resource not accessible by integration (HTTP 403)' >&2
            exit 1
        fi
        printf '%s\n' "$FAKE_WORKFLOW_RUNS" ;;
    *pulls/"$FAKE_PR"/requested_reviewers*)
        printf '%s\n' "$FAKE_REVIEW_REQUESTS" ;;
    *issues/"$FAKE_PR"/timeline*)
        printf '%s\n' "${FAKE_REST_TIMELINE:-$FAKE_REVIEW_TIMELINE}" ;;
    *issues/"$FAKE_PR"/comments*)
        printf '%s\n' "$FAKE_COMMENTS" ;;
    *PrOpenThreads*)
        if [ "$FAKE_THREADS" = fail ]; then
            echo 'GraphQL: bad query' >&2
            exit 1
        fi
        printf '%s\n' '{"data":{"repository":{"pullRequest":{"reviewThreads":'"$threads"'}}}}' ;;
    *PrThreadComments*)
        nodes="$FAKE_THREAD_COMMENTS"
        case "$*" in
            *'after: "CURSOR"'*) nodes="$FAKE_THREAD_COMMENTS_2" ;;
        esac
        printf '%s\n' '{"data":{"nodes":['"$nodes"']}}' ;;
    *PrThreadFiles*)
        printf '%s\n' '{"data":{"repository":{"f0":{"text":"let current = 1;","isBinary":false,"isTruncated":false}}}}' ;;
    *PrMergeConditions*)
        case "$*" in
            *branchProtectionRule*)
                [ "$FAKE_RULES" = hang ] && exec /bin/sleep 5
                if [ "$FAKE_RULES" = fail ]; then
                    echo "Field 'rules' doesn't exist on type 'Ref'" >&2
                    exit 1
                fi ;;
        esac
        am=true
        [ "$FAKE_AUTO_MERGE" = off ] && am=false
        printf '%s\n' '{"data":{"repository":{"pullRequest":{"mergeStateStatus":"'"${FAKE_MERGE_STATE_2:-$FAKE_MERGE_STATE}"'","baseRefName":"main","reviewDecision":"APPROVED","repository":{"autoMergeAllowed":'"$am"'},"mergeQueue":null,"baseRef":{"branchProtectionRule":null,"rules":{"nodes":[{"parameters":{"requiredReviewThreadResolution":true}}]}},"reviewThreads":'"$threads"'}}}}' ;;
    "pr merge"*)
        if [ "$FAKE_AUTO_MERGE" = off ]; then
            echo 'GraphQL: Auto merge is not allowed for this repository (enablePullRequestAutoMerge)' >&2
            exit 1
        fi ;;
    *PrGate*)
        if [ "$FAKE_GRAPHQL" = fail ]; then
            echo 'HTTP 404: Not Found' >&2
            exit 1
        fi
        gate_labels='{"name":"gru:auto-merge"}'
        [ "$FAKE_OPT_IN" = no ] && gate_labels=''
        [ -n "$FAKE_LABEL" ] && gate_labels="$gate_labels"',{"name":"'"$FAKE_LABEL"'"}'
        printf '%s\n' '{"data":{"repository":{"pullRequest":{"id":"PR_1","headRefOid":"abc","baseRefName":"main","state":"OPEN","labels":{"pageInfo":{"hasNextPage":false},"nodes":['"$gate_labels"']}}}}}' ;;
    *PrSnapshot*)
        if [ "$FAKE_GRAPHQL" = fail ]; then
            echo 'HTTP 404: Not Found' >&2
            exit 1
        fi
        if [ "$FAKE_SNAP" = error ]; then
            echo "GraphQL: Field 'bogus' doesn't exist on type 'PullRequest'" >&2
            exit 1
        fi
        next=false
        [ "$FAKE_SNAP" = truncated ] && next=true
        more=''
        [ -n "$FAKE_LABEL" ] && more=',{"name":"'"$FAKE_LABEL"'"}'
        printf '%s\n' '{"data":{"repository":{"pullRequest":{"headRefOid":"abc","baseRefName":"main","mergeable":"MERGEABLE","labels":{"pageInfo":{"hasNextPage":'"$next"'},"nodes":[{"name":"gru:auto-merge"}'"$more"']},"comments":{"pageInfo":{"hasNextPage":false},"nodes":[]},"reviews":{"pageInfo":{"hasNextPage":false},"nodes":[]},"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]},"commits":{"nodes":[]}}}}}' ;;
    *PrCommentCounts*)
        if [ "$FAKE_GRAPHQL" = fail ]; then
            echo 'HTTP 404: Not Found' >&2
            exit 1
        fi
        comment='{"authorAssociation":"OWNER","author":{"__typename":"User","login":"alice"}}'
        comments=''
        n=0
        while [ "$n" -lt "${FAKE_COMMENT_COUNT:-0}" ]; do
            comments="$comments${comments:+,}$comment"
            n=$((n + 1))
        done
        printf '%s\n' '{"data":{"repository":{"pullRequest":{"comments":{"pageInfo":{"hasNextPage":false},"nodes":['"$comments"']},"reviews":{"pageInfo":{"hasNextPage":false},"nodes":[]},"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}' ;;
    *disablePullRequestAutoMerge*|*dequeuePullRequest*)
        [ "$FAKE_CANCEL" = fail ] && exit 1
        # `fail_once`: the first cancel fails, later ones succeed.
        if [ "$FAKE_CANCEL" = fail_once ] && [ ! -f "$GRU_FAKE_GH_LOG.c" ]; then
            : > "$GRU_FAKE_GH_LOG.c"
            exit 1
        fi
        printf '{}\n' ;;
    *mergeStateStatus*)
        # `FAKE_MERGE_STATE` for the first read, `FAKE_MERGE_STATE_2` after.
        # Builtins only: the fake's PATH holds nothing but itself.
        n=0
        [ -f "$GRU_FAKE_GH_LOG.n" ] && read -r n < "$GRU_FAKE_GH_LOG.n"
        echo $((n + 1)) > "$GRU_FAKE_GH_LOG.n"
        st="$FAKE_MERGE_STATE"
        [ "$n" -ge 1 ] && [ -n "$FAKE_MERGE_STATE_2" ] && st="$FAKE_MERGE_STATE_2"
        mq=null
        [ "$FAKE_MERGE_QUEUE" = yes ] && mq='{"id":"MQ_1"}'
        printf '%s\n' '{"data":{"repository":{"pullRequest":{"mergeStateStatus":"'"$st"'","mergeQueue":'"$mq"'}}}}' ;;
    *autoMergeRequest*)
        [ "$FAKE_GRAPHQL" = fail ] && exit 1
        labels='{"name":"gru:auto-merge"}'
        [ "$FAKE_OPT_IN" = no ] && labels=''
        printf '%s\n' '{"data":{"repository":{"pullRequest":{"id":"PR_1","isInMergeQueue":false,"autoMergeRequest":{"enabledAt":"2026-01-01T00:00:00Z"},"mergeQueueEntry":null,"labels":{"nodes":['"$labels"']},"timelineItems":{"nodes":[]}}}}}' ;;
    *HEAD:*)
        [ "$FAKE_POLICY" = fail ] && exit 1
        printf '%s\n' '{"data":{"repository":{"p0":null,"d0":null,"p1":null,"d1":null,"p2":null,"d2":null}}}' ;;
    *pulls/"$FAKE_PR"/files*)
        [ "$FAKE_FILES" = fail ] && exit 1
        printf '%s\n' "$FAKE_FILES" ;;
    *repos/o/r/pulls/"$FAKE_PR"" --cache"*)
        printf '%s\n' '{"head":{"sha":"abc"},"base":{"ref":"main"},"mergeable":true,"labels":[{"name":"gru:auto-merge"}]}' ;;
    *repos/o/r/pulls/"$FAKE_PR"" "*)
        gate_labels='"gru:auto-merge"'
        [ "$FAKE_OPT_IN" = no ] && gate_labels=''
        printf '%s\n' '{"head":"abc","base":"main","labels":['"$gate_labels"'],"state":"open"}' ;;
    *pulls/"$FAKE_PR"/reviews/*/comments*)
        [ "$FAKE_REVIEW_COMMENTS" = fail ] && exit 1
        printf '%s\n' "$FAKE_REVIEW_COMMENTS" ;;
    "api user"*)
        printf 'gru-bot\n' ;;
    "issue view"*)
        [ -n "$FAKE_ISSUE" ] && printf '%s\n' "$FAKE_ISSUE" ;;
    *) ;;
esac
"#;

    /// See the module docs. `test` is the test's full path within the
    /// crate (e.g. `commands::lab::tests::test_x`).
    pub(crate) fn run_in_child(test: &str, env: &[(&str, &str)]) -> Option<Vec<String>> {
        use std::os::unix::fs::PermissionsExt;
        if std::env::var_os(LOG_VAR).is_some() {
            return None;
        }
        let fixture = tempfile::tempdir().unwrap();
        let gh = fixture.path().join("gh");
        let log = fixture.path().join("gh.log");
        std::fs::write(&gh, SCRIPT).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.env_clear()
            .env("PATH", fixture.path())
            .env("HOME", fixture.path())
            .env(LOG_VAR, &log)
            .args(["--exact", test]);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let output = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // Guard against the filter matching nothing (a vacuous pass).
        assert!(stdout.contains("1 passed"), "{stdout}");
        let calls = std::fs::read_to_string(log).unwrap_or_default();
        Some(
            calls
                .split('\u{1e}')
                .filter(|c| !c.is_empty())
                .map(str::to_string)
                .collect(),
        )
    }

    pub(crate) fn count(calls: &[String], needle: &str) -> usize {
        calls.iter().filter(|c| c.contains(needle)).count()
    }
}
