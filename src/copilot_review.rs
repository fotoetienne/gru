//! Recognizes GitHub Copilot reviews that approve a PR and raise nothing.
//!
//! Copilot re-reviews after every push, so a clean PR keeps collecting reviews
//! with nothing to act on. The PR monitor skips those instead of spending a
//! review round on them.
//!
//! The match is an allowlist over the whole body: text in an unknown place, an
//! unknown collapsible section, or an unfamiliar or hedged summary makes the
//! review "not clean", so it goes to the agent. If Copilot changes its format or
//! phrasing, the cost is an unneeded agent run.

use once_cell::sync::Lazy;
use regex::Regex;

/// GraphQL reports the login without the `[bot]` suffix that REST includes.
pub(crate) const COPILOT_REVIEWER_LOGIN: &str = "copilot-pull-request-reviewer";

/// Whether `login` is the Copilot reviewer. REST spells it
/// `copilot-pull-request-reviewer[bot]` on reviews but `Copilot` on review
/// requests and in the timeline.
pub(crate) fn is_copilot_reviewer(login: &str) -> bool {
    login.strip_suffix("[bot]").unwrap_or(login) == COPILOT_REVIEWER_LOGIN || login == "Copilot"
}

const APPROVAL_HEADING: &str = "### 🟢 Approval recommended";
const NO_OPEN_ISSUES: &str = "**No open issues** 🎉";

static HTML_COMMENT: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)<!--.*?-->").unwrap());

/// Collapsible sections that never hold open feedback: the PR overview and
/// the list of already resolved threads. The lazy match ends at the first
/// `</details>`, so a nested section leaves text behind and fails the match.
static INFORMATIONAL_SECTION: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?s)<details>\s*<summary><strong>(?:What changed in this PR|\d+ resolved since last review)</strong></summary>.*?</details>",
    )
    .unwrap()
});

static REVIEW_EFFORT: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^<sub>Review effort: [\w ()]+</sub>$").unwrap());

/// The sentences Copilot uses when it has nothing to raise: "No active review
/// issues remain for the X changes." or "The X has no active review issues."
///
/// Only known verb phrases may follow "issues". "No ... issues block X" isn't
/// one of them, since it leaves room for non-blocking issues. `desc` is the
/// free-text description of the change; [`DESCRIPTION_CAVEAT`] vets it. A dot
/// is allowed only inside a name such as `monitor.rs`.
static CLEAN_SUMMARY: Lazy<Regex> = Lazy::new(|| {
    const DESC: &str = r"(?:[^,;:.!?()]|\.[a-z0-9])+";
    Regex::new(&format!(
        r"^(?:(?:No|There are no) (?:active review|actionable|active) issues(?: remain| (?:are|were) (?:identified|found|reported|recorded))?(?: (?:for|in) (?P<desc>{DESC}))?|The (?P<subject>{DESC}) (?:has|have) no active review issues)\.$",
    ))
    .unwrap()
});

/// Wording that a plain description of a change doesn't need, and that could
/// add a claim, caveat or request to it: "... for the X changes and the retry
/// path is untested". "and" alone is fine: "... that detect X and pause Y".
static DESCRIPTION_CAVEAT: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?:is|are|was|were|be|been|has|have|had|does|do|did|not|cannot|needs?|lacks?|leaks?|fails?|remains?|remaining|still|untested|because|since|so|but|yet|while|whereas|however|although|though|except|unless|until|despite|nits?|minor|concerns?|caveats?|consider|should|must|recommend(?:s|ed)?|suggest(?:s|ed|ions?)?|verify|confirm|please|may|might|can|could|would)\b|n['’]t\b|[–—]",
    )
    .unwrap()
});

fn is_clean_summary(summary: &str) -> bool {
    CLEAN_SUMMARY.captures(summary).is_some_and(|c| {
        c.name("desc")
            .or_else(|| c.name("subject"))
            .map_or(true, |d| !DESCRIPTION_CAVEAT.is_match(d.as_str()))
    })
}

/// Whether this is a Copilot review that recommends approval, lists no open
/// issues, and says nothing else that might need a response.
///
/// Looks only at the review itself; callers must also check that it has no
/// inline comments.
pub(crate) fn is_clean_approval(login: &str, state: &str, body: &str) -> bool {
    if login.strip_suffix("[bot]").unwrap_or(login) != COPILOT_REVIEWER_LOGIN {
        return false;
    }
    // An empty state means the payload omitted it; treated as COMMENTED
    // elsewhere too.
    if !matches!(state, "" | "COMMENTED" | "APPROVED") {
        return false;
    }

    let body = HTML_COMMENT.replace_all(body, "");
    let body = INFORMATIONAL_SECTION.replace_all(&body, "");
    let lines: Vec<&str> = body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();

    let summary = match lines.as_slice() {
        [APPROVAL_HEADING, summary, NO_OPEN_ISSUES] => summary,
        [APPROVAL_HEADING, summary, NO_OPEN_ISSUES, effort] if REVIEW_EFFORT.is_match(effort) => {
            summary
        }
        _ => return false,
    };
    is_clean_summary(summary)
}

/// Review bodies from real PRs, shared with the monitor's tests.
#[cfg(test)]
pub(crate) mod fixtures {
    pub(crate) const LOGIN: &str = "copilot-pull-request-reviewer[bot]";

    /// Round 5 on #1043: nothing to address.
    pub(crate) const APPROVAL: &str = "<!-- ccr-overview-v2 -->

### 🟢 Approval recommended

No active review issues remain for the changes that recognize Claude quota exhaustion and pause the backend.

**No open issues** 🎉

<sub>Review effort: Balanced (adaptive)</sub>";

    /// Round 4 on #1043: no open issues, but the summary describes a real one.
    pub(crate) const CLOSER_LOOK: &str = "<!-- ccr-overview-v2 -->

### 🔵 Needs a closer look

Human assessment is needed because both new tests depend on the local clock and can fail when the expected reset time falls in a daylight-saving gap.

**No open issues** 🎉

<details>
<summary><strong>2 resolved since last review</strong></summary>

- [DST-gap reset times incorrectly trigger the one-hour fallback](https://github.com/fotoetienne/gru/pull/1043#discussion_r4987896070)
- [Parse reset time on the target date to avoid DST-gap rejection](https://github.com/fotoetienne/gru/pull/1043#discussion_r4987884640)
</details>

<sub>Review effort: Balanced (adaptive)</sub>";
}

#[cfg(test)]
mod tests {
    use super::fixtures::{APPROVAL, CLOSER_LOOK, LOGIN};
    use super::*;

    fn is_clean(body: &str) -> bool {
        is_clean_approval(LOGIN, "COMMENTED", body)
    }

    /// An approval with `extra` placed before the review-effort footer.
    fn approval_with(extra: &str) -> String {
        APPROVAL.replace("<sub>", &format!("{extra}\n\n<sub>"))
    }

    #[test]
    fn clean_approval_matches_rest_and_graphql_logins() {
        assert!(is_clean(APPROVAL));
        assert!(is_clean_approval(
            "copilot-pull-request-reviewer",
            "COMMENTED",
            APPROVAL
        ));
        assert!(is_clean(&APPROVAL.replace('\n', "\r\n")));
    }

    #[test]
    fn clean_approval_matches_observed_summaries() {
        for summary in [
            "No active review issues were identified for the Claude quota-handling changes.",
            "There are no active review issues for the CI polling migration.",
            "The dependency lookup migration has no active review issues.",
            "The Antigravity configuration changes have no active review issues.",
            "No active review issues remain for the change protecting never-pushed branches from cleanup.",
            "No active review issues remain for the `monitor.rs` changes.",
            "No actionable issues were found in the reviewed changes.",
        ] {
            let body = format!("{APPROVAL_HEADING}\n\n{summary}\n\n{NO_OPEN_ISSUES}");
            assert!(is_clean(&body), "{summary}");
        }
    }

    #[test]
    fn clean_approval_allows_informational_sections() {
        assert!(is_clean(&approval_with(
            "<details>\n<summary><strong>1 resolved since last review</strong></summary>\n\n\
             - [Fix it](https://example.com)\n</details>"
        )));
        assert!(is_clean(&approval_with(
            "<details>\n<summary><strong>What changed in this PR</strong></summary>\n\n\
             Adds a thing that should work.\n\n| File | Description |\n| ---- | ---- |\n</details>"
        )));
    }

    #[test]
    fn closer_look_is_not_clean() {
        assert!(!is_clean(CLOSER_LOOK));
    }

    #[test]
    fn approval_with_open_issue_is_not_clean() {
        // Copilot can recommend approval while issues stay open (#1040).
        assert!(!is_clean(&APPROVAL.replace(
            NO_OPEN_ISSUES,
            "<details open>\n<summary><strong>1 open issue</strong></summary>\n\n\
             - [Restore model-wait state](https://example.com)\n</details>"
        )));
    }

    #[test]
    fn approval_with_hedged_summary_is_not_clean() {
        for summary in [
            "No blocking issues were identified; remaining feedback is limited to a documentation nit.",
            "Only a minor documentation nit remains; it does not block approval.",
            "No active review issues remain, but the retry path is untested.",
            "No active review issues remain; the retry path is untested.",
            "No active review issues remain. The retry path is untested.",
            "No active review issues remain while the lock leaks on errors.",
            "No blocking issues were found, yet the lock is never released on the error path.",
            "No active review issues remain and the retry path is untested.",
            "No active review issues remain because the lock leak was deferred to a follow-up.",
            "No active review issues remain for the monitor changes and the retry path is untested.",
            "No active review issues remain for the monitor changes because the leak was deferred.",
            "The retry path is untested and the changes have no active review issues.",
            "No open issues block merging.",
            "No active review issues block the named agent profile changes.",
            "One documentation issue remains and does not block approval.",
            "The change looks safe; please confirm the migration was run on staging.",
        ] {
            let body = format!("{APPROVAL_HEADING}\n\n{summary}\n\n{NO_OPEN_ISSUES}");
            assert!(!is_clean(&body), "{summary}");
        }
    }

    #[test]
    fn approval_with_unrecognized_content_is_not_clean() {
        assert!(!is_clean(&approval_with("The lock is never released.")));
        assert!(!is_clean(&approval_with(
            "<details>\n<summary><strong>Previously missed (1)</strong></summary>\n\nX\n</details>"
        )));
        // Unknown section nested in an allowed one.
        assert!(!is_clean(&approval_with(
            "<details>\n<summary><strong>What changed in this PR</strong></summary>\n\
             <details>\n<summary>Suppressed comments</summary>\nX\n</details>\n</details>"
        )));
    }

    #[test]
    fn other_authors_and_states_are_not_clean() {
        assert!(!is_clean_approval("alice", "COMMENTED", APPROVAL));
        assert!(!is_clean_approval("other[bot]", "COMMENTED", APPROVAL));
        assert!(!is_clean_approval(LOGIN, "CHANGES_REQUESTED", APPROVAL));
        assert!(!is_clean(""));
    }
}
