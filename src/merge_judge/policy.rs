//! Repo merge-policy loading, validation, and policy-file protection.

use super::*;

/// Where to look for the repo merge policy, in order. Same order GitHub uses
/// for community health files; the first file found wins.
pub(crate) const MERGE_POLICY_PATHS: [&str; 3] = [
    ".github/MERGE_POLICY.md",
    "MERGE_POLICY.md",
    "docs/MERGE_POLICY.md",
];

/// Maximum policy size injected into the judge prompt.
pub(super) const MAX_POLICY_BYTES: usize = 20_000;

/// Hidden marker embedded in observe-mode comments, followed by the head SHA.
/// Used to post at most one observe comment per head SHA across restarts.
pub(super) const OBSERVE_MARKER_PREFIX: &str = "<!-- gru-merge-policy-observe sha=";

/// Policy inputs a caller already fetched, so `evaluate` doesn't fetch them
/// again. `None` fields are fetched by `evaluate`.
#[derive(Debug, Default)]
pub(crate) struct PolicyInputs {
    /// Changed files and the head SHA they were fetched for. Ignored (and
    /// re-fetched) if the head `evaluate` snapshots is different, so the
    /// protected-file check and the prompt always describe the judged head.
    pub(crate) changed_files: Option<(String, Vec<String>)>,
    /// `Some(None)` means "looked up, repo has no policy".
    pub(crate) policy: Option<Option<MergePolicy>>,
    /// `policy_mode = "observe"`: never cancel GitHub merges or label.
    pub(crate) observe: bool,
}

/// The policy inputs (changed files or the policy itself) couldn't be read,
/// so Gru can't confirm this PR may merge. Fail closed in enforce mode:
/// cancel any GitHub queue entry or auto-merge (e.g. one left from before a
/// restart). This holds even if an earlier head had no policy: the new head
/// may add a policy file, or one may have landed on the default branch.
/// Best effort; the evaluation is recorded as a failure either way.
pub(super) async fn cancel_on_policy_input_failure(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    observe: bool,
    state: &mut JudgeState,
) {
    if observe {
        return;
    }
    let result = cancel_github_merge(host, owner, repo, pr_number).await;
    if let Err(e) = &result {
        log::warn!(
            "Failed to cancel GitHub merge for PR #{pr_number} after policy input failure: {e:#}"
        );
    }
    state.note_cancel_result(result.is_ok());
}

/// Use preloaded changed files only if they were fetched for `judged_head`.
pub(super) fn preloaded_files_for(
    files_head: &str,
    judged_head: &str,
    files: Vec<String>,
) -> Option<Vec<String>> {
    (files_head == judged_head).then_some(files)
}

/// A repo merge policy loaded from the default branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MergePolicy {
    /// Which of `MERGE_POLICY_PATHS` the policy was read from.
    pub(crate) path: &'static str,
    pub(crate) content: String,
}

/// GraphQL query fetching every policy candidate in one call. Each
/// `HEAD:<path>` expression resolves against the repository's default
/// branch, never the PR head, so a PR cannot loosen its own merge rules.
pub(super) fn policy_lookup_query() -> String {
    // d{i} lists the parent directory so the file's mode is visible: a
    // symlink resolves to a Blob holding the link target path, which must
    // not be mistaken for policy text. A symlinked parent (`.github` or
    // `docs`) is itself such a Blob, so d{i} then returns its target.
    let fields: String = MERGE_POLICY_PATHS
        .iter()
        .enumerate()
        .map(|(i, path)| {
            let parent = policy_parent_dir(path);
            format!(
                " p{i}: object(expression: \"HEAD:{path}\") {{ ... on Blob {{ text isBinary isTruncated byteSize }} }}\
                 d{i}: object(expression: \"HEAD:{parent}\") {{ ... on Tree {{ entries {{ name mode }} }} ... on Blob {{ text }} }}"
            )
        })
        .collect();
    format!(
        "query($owner: String!, $repo: String!) {{ repository(owner: $owner, name: $repo) {{{fields} }} }}"
    )
}

/// Git file mode of a symbolic link (0o120000).
pub(super) const GIT_MODE_SYMLINK: i64 = 0o120000;

/// Directory containing a policy path ("" for the repo root).
pub(super) fn policy_parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// True if the parent-directory listing `tree` shows `path` as a symlink.
pub(super) fn policy_is_symlink(tree: Option<&serde_json::Value>, path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    tree.and_then(|t| t.get("entries"))
        .and_then(|e| e.as_array())
        .is_some_and(|entries| {
            entries.iter().any(|e| {
                e.get("name").and_then(|n| n.as_str()) == Some(name)
                    && e.get("mode").and_then(|m| m.as_i64()) == Some(GIT_MODE_SYMLINK)
            })
        })
}

/// Pick the policy from a `policy_lookup_query` response, honoring the
/// lookup order. Missing paths, directories, and empty files are skipped.
///
/// A policy file the judge cannot read in full (binary, truncated by the
/// API, or over `MAX_POLICY_BYTES`) is an error rather than "no policy":
/// falling through would let the judge merge what the policy escalates.
#[cfg(test)]
pub(super) fn select_policy(json: &str) -> Result<Option<MergePolicy>> {
    select_policy_with(json, &[])
}

/// [`select_policy`], treating the symlinked parent directories in
/// `clear_links` as holding no policy (their targets were checked).
pub(super) fn select_policy_with(
    json: &str,
    clear_links: &[String],
) -> Result<Option<MergePolicy>> {
    let val: serde_json::Value =
        serde_json::from_str(json).context("Failed to parse merge policy query response")?;
    if let Some(errors) = val.get("errors").filter(|e| !e.is_null()) {
        anyhow::bail!("Merge policy query returned errors: {errors}");
    }
    let repository = val
        .pointer("/data/repository")
        .filter(|v| !v.is_null())
        .context("Merge policy query returned no repository")?;

    // The root listing (from the root-level path's parent lookup) shows
    // whether `.github` or `docs` is a symlink. `HEAD:<link>/MERGE_POLICY.md`
    // resolves to nothing, which would otherwise read as "no policy there".
    let root_listing = MERGE_POLICY_PATHS
        .iter()
        .position(|p| policy_parent_dir(p).is_empty())
        .and_then(|i| repository.get(format!("d{i}")));
    for (i, path) in MERGE_POLICY_PATHS.iter().enumerate() {
        let parent = policy_parent_dir(path);
        if !parent.is_empty() && policy_is_symlink(root_listing, parent) {
            if clear_links.iter().any(|c| c == parent) {
                // Its target has no policy file: nothing hidden here.
                continue;
            }
            anyhow::bail!(
                "`{parent}` is a symlink on the default branch and its target has (or may \
                 have) {path}, which Gru can't read through a link; make `{parent}` a regular \
                 directory or move the policy"
            );
        }
        let Some(blob) = repository.get(format!("p{i}")).filter(|v| !v.is_null()) else {
            continue;
        };
        // A tree (directory) at the path matches none of the Blob fields.
        if blob.get("isBinary").is_none() {
            continue;
        }
        if policy_is_symlink(repository.get(format!("d{i}")), path) {
            anyhow::bail!("Merge policy {path} is a symlink; it must be a regular file");
        }
        if blob.get("isBinary").and_then(|b| b.as_bool()) == Some(true) {
            anyhow::bail!("Merge policy {path} is a binary file; it must be plain text");
        }
        if blob.get("isTruncated").and_then(|b| b.as_bool()) == Some(true) {
            anyhow::bail!("Merge policy {path} is too large for the GitHub API to return");
        }
        let Some(text) = blob.get("text").and_then(|t| t.as_str()) else {
            anyhow::bail!("Merge policy {path} has no readable text");
        };
        if text.trim().is_empty() {
            continue;
        }
        if text.len() > MAX_POLICY_BYTES {
            anyhow::bail!(
                "Merge policy {path} is {} bytes; the limit is {MAX_POLICY_BYTES}. Shorten it.",
                text.len()
            );
        }
        return Ok(Some(MergePolicy {
            path,
            content: text.to_string(),
        }));
    }
    Ok(None)
}

/// Load the repo merge policy from the default branch, or `None` if the repo
/// has no policy file. Errors mean the lookup itself failed; callers must not
/// treat that as "no policy".
pub(crate) async fn load_merge_policy(
    host: &str,
    owner: &str,
    repo: &str,
) -> Result<Option<MergePolicy>> {
    let query_arg = format!("query={}", policy_lookup_query());
    let owner_arg = format!("owner={owner}");
    let repo_arg = format!("repo={repo}");
    let output = github::run_gh_with_retry(
        host,
        &[
            // No --cache: a stale answer could miss a just-merged policy.
            "api", "graphql", "-f", &query_arg, "-f", &owner_arg, "-f", &repo_arg,
        ],
    )
    .await
    .context("Failed to look up MERGE_POLICY.md on the default branch")?;
    // A symlinked `.github` or `docs` hides whether a policy is behind it.
    // Follow each link once: if its target has no MERGE_POLICY.md, the repo
    // behaves as if the directory had none (so a symlinked `docs/` in a repo
    // without a policy changes nothing). Otherwise selection fails closed.
    let mut clear_links = Vec::new();
    for (parent, target) in symlinked_policy_dirs(&output) {
        let clear = match target.as_deref().map(resolve_link_target) {
            // Unreadable link target: can't rule a policy out.
            None => false,
            // Points outside the repo: no policy file can be there.
            Some(None) => true,
            Some(Some(dir)) => link_target_lacks_policy(host, owner, repo, &dir)
                .await
                .unwrap_or_else(|e| {
                    log::warn!("Could not check symlinked `{parent}` for a merge policy: {e:#}");
                    false
                }),
        };
        if clear {
            clear_links.push(parent);
        }
    }
    select_policy_with(&output, &clear_links)
}

/// Policy parent directories (`.github`, `docs`) that are symlinks on the
/// default branch, with each link's target text if the response had it.
pub(super) fn symlinked_policy_dirs(json: &str) -> Vec<(String, Option<String>)> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(repository) = val.pointer("/data/repository") else {
        return Vec::new();
    };
    let root_listing = MERGE_POLICY_PATHS
        .iter()
        .position(|p| policy_parent_dir(p).is_empty())
        .and_then(|i| repository.get(format!("d{i}")));
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for (i, path) in MERGE_POLICY_PATHS.iter().enumerate() {
        let parent = policy_parent_dir(path);
        if parent.is_empty()
            || !policy_is_symlink(root_listing, parent)
            || out.iter().any(|(p, _)| p == parent)
        {
            continue;
        }
        let target = repository
            .pointer(&format!("/d{i}/text"))
            .and_then(|t| t.as_str())
            .map(str::to_string);
        out.push((parent.to_string(), target));
    }
    out
}

/// Resolve a top-level symlink's target to a repo path ("" for the root),
/// or `None` if it points outside the repo (absolute, or `..` past the
/// root), where GitHub has no file to read.
pub(super) fn resolve_link_target(target: &str) -> Option<String> {
    let target = target.trim_end_matches('\n');
    if target.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    Some(parts.join("/"))
}

/// True if the repo path `dir` (a symlink target) is absent, or is a
/// directory with no `MERGE_POLICY.md`. Anything else (a policy file, or
/// another symlink) is false: Gru can't rule out a policy there.
pub(super) async fn link_target_lacks_policy(
    host: &str,
    owner: &str,
    repo: &str,
    dir: &str,
) -> Result<bool> {
    const QUERY: &str = "query=query($owner: String!, $repo: String!, $expr: String!) { \
         repository(owner: $owner, name: $repo) { object(expression: $expr) { \
         __typename ... on Tree { entries { name } } } } }";
    let owner_arg = format!("owner={owner}");
    let repo_arg = format!("repo={repo}");
    // A variable, not interpolated: the target is repo content.
    let expr_arg = format!("expr=HEAD:{dir}");
    let output = github::run_gh_with_retry(
        host,
        &[
            "api", "graphql", "-f", QUERY, "-f", &owner_arg, "-f", &repo_arg, "-f", &expr_arg,
        ],
    )
    .await
    .context("Failed to look up a symlinked policy directory's target")?;
    link_target_lacks_policy_from(&output, dir)
}

pub(super) fn link_target_lacks_policy_from(json: &str, dir: &str) -> Result<bool> {
    let val: serde_json::Value =
        serde_json::from_str(json).context("Failed to parse symlink target lookup")?;
    if let Some(errors) = val.get("errors").filter(|e| !e.is_null()) {
        anyhow::bail!("Symlink target lookup returned errors: {errors}");
    }
    let repository = val
        .pointer("/data/repository")
        .filter(|v| !v.is_null())
        .context("Symlink target lookup returned no repository")?;
    let Some(object) = repository.get("object").filter(|o| !o.is_null()) else {
        // Nothing at the path. For a top-level target that's a dangling
        // link. For a nested one (`a/b`), GitHub also returns null when an
        // intermediate directory (`a`) is itself a symlink, which could
        // hide a policy: fail closed.
        return Ok(!dir.contains('/'));
    };
    if object.get("__typename").and_then(|t| t.as_str()) != Some("Tree") {
        return Ok(false);
    }
    Ok(!object
        .pointer("/entries")
        .and_then(|e| e.as_array())
        .is_some_and(|entries| {
            entries
                .iter()
                .any(|e| e.get("name").and_then(|n| n.as_str()) == Some("MERGE_POLICY.md"))
        }))
}

/// The pull request files API returns at most this many files.
pub(super) const MAX_PR_FILES_LISTED: usize = 3000;

/// List the files a PR touches. Renamed files contribute both the old and
/// the new path.
///
/// Errors when the list may be incomplete (the API caps it at 3000 files),
/// since a missing entry could hide a change to the policy file.
pub(crate) async fn fetch_pr_changed_files(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
) -> Result<Vec<String>> {
    let repo_full = github::repo_slug(owner, repo);
    let endpoint = format!("repos/{repo_full}/pulls/{pr_number}/files?per_page=100");
    let output = github::run_gh_with_retry(
        host,
        &[
            // No --cache: a list cached against an older head could miss a
            // freshly pushed policy edit.
            "api",
            &endpoint,
            "--paginate",
            "--jq",
            // One JSON array per file, so names containing newlines or tabs
            // can't split into (or forge) extra entries.
            ".[] | [.filename, .previous_filename] | @json",
        ],
    )
    .await
    .with_context(|| format!("Failed to list changed files for PR #{pr_number}"))?;
    parse_changed_files(&output)
}

/// Parse `fetch_pr_changed_files` output: one `[filename, previous_filename]`
/// JSON array per file (`previous_filename` is null unless renamed).
pub(super) fn parse_changed_files(output: &str) -> Result<Vec<String>> {
    let mut files = Vec::new();
    let mut file_count = 0;
    for line in output.lines().filter(|l| !l.trim().is_empty()) {
        let (name, previous): (String, Option<String>) = serde_json::from_str(line)
            .with_context(|| format!("Unexpected changed-files entry: {line:?}"))?;
        file_count += 1;
        files.push(name);
        files.extend(previous);
    }
    if file_count >= MAX_PR_FILES_LISTED {
        anyhow::bail!(
            "PR touches {file_count}+ files, more than GitHub lists; cannot confirm it leaves MERGE_POLICY.md unchanged"
        );
    }
    Ok(files)
}

/// Return the first changed path that is a merge policy location. Matching
/// is case-insensitive so case-only variants cannot slip past the guard.
pub(crate) fn find_policy_file_change(changed_files: &[String]) -> Option<&str> {
    changed_files
        .iter()
        .map(String::as_str)
        .find(|f| MERGE_POLICY_PATHS.iter().any(|p| f.eq_ignore_ascii_case(p)))
}

/// Rule cited by `policy_change_escalation`.
pub(super) const PROTECTED_FILE_RULE: &str =
    "Protected file: a PR that changes MERGE_POLICY.md always needs human review.";

/// Deterministic verdict for a PR that changes the merge policy file.
/// A PR changes the policy file at `path`: escalate it for human review
/// once per head and base (enforce), or report that once per head
/// (observe). Failed escalation steps are retried via the pending
/// escalation.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_policy_file_change(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    head_sha: &str,
    base_ref: &str,
    path: &str,
    observe: bool,
    minion_id: Option<&str>,
    state: &mut JudgeState,
) {
    let response = policy_change_escalation(path);
    if observe {
        post_observe_verdict_at(
            host, owner, repo, pr_number, head_sha, state, &response, minion_id,
        )
        .await;
    } else if !state.protected_escalated_for(head_sha, base_ref) {
        println!(
            "🚨 PR #{pr_number} in {owner}/{repo} changes {path} — escalating for human review"
        );
        state.mark_protected_escalated(head_sha, base_ref);
        escalate_pr_at(
            host,
            owner,
            repo,
            pr_number,
            Some(head_sha.to_string()),
            Some(base_ref.to_string()),
            &response,
            minion_id,
            state,
        )
        .await;
    }
}

/// Policy-file protection that doesn't wait for merge readiness: a draft,
/// failing, or unapproved PR that changes the policy file still gets
/// `gru:needs-human-review` (or an observe report) as soon as it's seen.
/// Lists the PR's files once per head and base. A failed listing is only
/// logged: the PR isn't ready, so it can't merge, and the readiness path
/// checks again (failing closed) before any merge.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn protect_policy_change_at(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    head_sha: &str,
    base_ref: &str,
    observe: bool,
    minion_id: Option<&str>,
    state: &mut JudgeState,
) {
    // An observe report whose post failed is retried here too, before the
    // per-head cache below, so it doesn't wait for the PR to become ready.
    if observe {
        retry_pending_observe(host, owner, repo, pr_number, state, minion_id).await;
    }
    if state.policy_change_checked_for(head_sha, base_ref) {
        return;
    }
    match fetch_pr_changed_files(host, owner, repo, pr_number).await {
        Ok(files) => {
            if let Some(path) = find_policy_file_change(&files) {
                handle_policy_file_change(
                    host, owner, repo, pr_number, head_sha, base_ref, path, observe, minion_id,
                    state,
                )
                .await;
            }
            state.mark_policy_change_checked(head_sha, base_ref);
        }
        Err(e) => log::warn!("Could not check PR #{pr_number} for a policy-file change: {e:#}"),
    }
}

/// [`protect_policy_change_at`] for the PR's current head and base, if it
/// is open and opted in (`gru:auto-merge`): Gru doesn't label or cancel
/// merges on PRs it wasn't asked to merge.
pub(crate) async fn protect_policy_change(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    observe: bool,
    minion_id: Option<&str>,
    state: &mut JudgeState,
) {
    match fetch_pr_gate(host, owner, repo, pr_number).await {
        Ok(g) if g.state == "open" && g.labels.iter().any(|l| l == labels::AUTO_MERGE) => {
            protect_policy_change_at(
                host, owner, repo, pr_number, &g.head, &g.base, observe, minion_id, state,
            )
            .await;
        }
        Ok(_) => {}
        Err(e) => {
            log::warn!("Could not read PR #{pr_number} to check for a policy-file change: {e:#}")
        }
    }
}

pub(crate) fn policy_change_escalation(path: &str) -> JudgeResponse {
    JudgeResponse {
        confidence: 10,
        action: JudgeAction::Escalate,
        reasoning: format!(
            "This PR changes `{path}`, the repo's merge policy. Changes to the merge \
             policy always need human review, whatever the policy says."
        ),
        policy_rule: Some(PROTECTED_FILE_RULE.to_string()),
        policy_applied: true,
    }
}
