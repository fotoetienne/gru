use anyhow::{Context, Result};

use crate::commands::child_process;
use crate::git;
use crate::tmux::TmuxGuard;

/// Product manager skill content, embedded at compile time.
const PM_SKILL: &str = include_str!("../../.claude/skills/product-manager/SKILL.md");

/// Project manager (TPM) skill content, embedded at compile time.
const TPM_SKILL: &str = include_str!("../../.claude/skills/project-manager/SKILL.md");

/// Handles the `gru pm` command — interactive PM session.
pub async fn handle_pm(
    prompt: Option<String>,
    agent: Option<String>,
    verbose: bool,
) -> Result<i32> {
    launch_skill_session("pm", PM_SKILL, prompt, agent, verbose).await
}

/// Handles the `gru tpm` command — interactive TPM session.
pub async fn handle_tpm(
    prompt: Option<String>,
    agent: Option<String>,
    verbose: bool,
) -> Result<i32> {
    launch_skill_session("tpm", TPM_SKILL, prompt, agent, verbose).await
}

/// Launches an interactive agent session with the given skill as the system prompt.
///
/// When `prompt` is `Some`, the backend passes it after `--` so it becomes the
/// first message in the interactive session.
async fn launch_skill_session(
    role_name: &str,
    skill_content: &str,
    prompt: Option<String>,
    agent: Option<String>,
    verbose: bool,
) -> Result<i32> {
    crate::agent_registry::validate_explicit_agent(agent.as_deref())?;
    let _tmux_guard = TmuxGuard::new(&format!("gru:{role_name}"));

    let repo_root = git::detect_git_repo().await.map_err(|_| {
        anyhow::anyhow!("Not inside a git repository. Run `gru {role_name}` from within a project.")
    })?;

    if verbose {
        eprintln!("Working directory: {}", repo_root.display());
        eprintln!("Starting {role_name} session...");
    }

    // Strip YAML frontmatter from the skill content (delimited by --- lines)
    let system_prompt = strip_frontmatter(skill_content);

    // PM/TPM sessions run `gh` against the repo they were launched from, so
    // resolve its host the same way `gru chat` does.
    let (owner, repo_name) = detect_owner_repo().await.unzip();
    let github_host =
        crate::gh_host::resolve_interactive_gh_host(owner.as_deref(), repo_name.as_deref()).await;
    if verbose {
        match &github_host {
            Some(host) => eprintln!("GitHub host: {host}"),
            None => eprintln!("GitHub host: unresolved (leaving GH_HOST unset)"),
        }
    }

    // Precedence: --agent > [repos."<spec>"] agent > [github_hosts.<name>]
    // agent > [agent] default. The lookup needs both the repo and its host.
    let agent_name = crate::agent_registry::agent_name_for_target(
        agent.as_deref(),
        match (&github_host, &owner, &repo_name) {
            (Some(host), Some(owner), Some(repo)) => {
                Some((host.as_str(), owner.as_str(), repo.as_str()))
            }
            _ => None,
        },
    );
    let backend = crate::agent_registry::resolve_backend(&agent_name)?;
    let mut cmd = backend
        .build_interactive_command(
            &repo_root,
            system_prompt,
            prompt.as_deref(),
            github_host.as_deref(),
        )
        .ok_or_else(|| {
            crate::agent_registry::interactive_unsupported_error(role_name, &agent_name)
        })?;

    let mut child = cmd.spawn().with_context(|| {
        crate::agent::spawn_error_context(backend.as_ref(), &cmd, &format!("for gru {role_name}"))
    })?;

    let status = child_process::wait_with_ctrlc_handling(&mut child).await?;

    Ok(if status.success() { 0 } else { 1 })
}

/// Resolves `(owner, repo)` from the current checkout's GitHub remote.
///
/// Returns `None` when no recognized remote exists; the caller then falls back
/// to the non-owner-specific host resolution path.
async fn detect_owner_repo() -> Option<(String, String)> {
    let host_registry = crate::config::load_host_registry();
    let remote_url = git::get_github_remote(&host_registry).await.ok()?;
    let (_host, owner, repo) = git::parse_github_remote(&remote_url, &host_registry).ok()?;
    Some((owner, repo))
}

/// Strips YAML frontmatter (delimited by `---`) from the beginning of a string.
///
/// Both the opening and closing `---` must appear on their own lines. Handles
/// both LF (`\n`) and CRLF (`\r\n`) line endings. This prevents horizontal rules
/// or dashes embedded in values from being misinterpreted as frontmatter delimiters.
fn strip_frontmatter(content: &str) -> &str {
    // Opening delimiter must be exactly "---" followed by a newline
    let after_opening = if let Some(rest) = content.strip_prefix("---\n") {
        rest
    } else if let Some(rest) = content.strip_prefix("---\r\n") {
        rest
    } else {
        return content;
    };

    // Find the closing "---" on its own line
    for (pos, _) in after_opening.match_indices("\n---") {
        let rest = &after_opening[pos + 4..]; // skip "\n---"
        if rest.is_empty() || rest.starts_with('\n') {
            return rest.strip_prefix('\n').unwrap_or(rest);
        }
        if let Some(after_crlf) = rest.strip_prefix("\r\n") {
            return after_crlf;
        }
    }
    content // No valid closing delimiter found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pm_skill_embedded() {
        assert!(!PM_SKILL.is_empty());
        assert!(PM_SKILL.contains("product manager"));
    }

    #[test]
    fn test_tpm_skill_embedded() {
        assert!(!TPM_SKILL.is_empty());
        assert!(TPM_SKILL.contains("project management"));
    }

    #[test]
    fn test_strip_frontmatter_with_yaml() {
        let content = "---\nname: test\ntype: skill\n---\n\nActual content here.";
        let result = strip_frontmatter(content);
        assert_eq!(result, "\nActual content here.");
    }

    #[test]
    fn test_strip_frontmatter_without_yaml() {
        let content = "No frontmatter here.\nJust content.";
        let result = strip_frontmatter(content);
        assert_eq!(result, content);
    }

    #[test]
    fn test_strip_frontmatter_closing_requires_own_line() {
        // "--- extra" must NOT be treated as a closing delimiter
        let content = "---\nname: test\n--- extra\n\nContent.";
        let result = strip_frontmatter(content);
        assert_eq!(result, content);
    }

    #[test]
    fn test_strip_frontmatter_closing_with_trailing_content() {
        // "--- extra" must NOT be treated as closing delimiter
        let input = "---\nkey: val\n--- extra\n---\nBody";
        assert_eq!(strip_frontmatter(input), "Body");
    }

    #[test]
    fn test_strip_frontmatter_no_trailing_newline() {
        let content = "---\nname: test\n---";
        let result = strip_frontmatter(content);
        assert_eq!(result, "");
    }

    #[test]
    fn test_strip_frontmatter_only_opening() {
        let content = "---\nno closing delimiter\nstill going";
        let result = strip_frontmatter(content);
        assert_eq!(result, content);
    }

    #[test]
    fn test_strip_frontmatter_opening_not_own_line() {
        // "--- something" at the start is NOT valid opening frontmatter
        let content = "--- something\nname: test\n---\nBody";
        assert_eq!(strip_frontmatter(content), content);
    }

    #[test]
    fn test_strip_frontmatter_crlf() {
        let content = "---\r\nname: test\r\n---\r\nBody here.";
        assert_eq!(strip_frontmatter(content), "Body here.");
    }
}
