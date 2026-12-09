//! Agent backend quota / usage-limit detection and cross-process pause state.
//!
//! Agent CLIs report an exhausted subscription quota as an ordinary error,
//! e.g. `agy`'s
//!
//! ```text
//! ⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in
//! 4h18m13s.
//! ```
//!
//! or Claude Code's `Claude AI usage limit reached|1760000000`. Retrying such
//! a failure immediately just hits the same quota, so Gru classifies these
//! messages ([`detect_quota_exhaustion`]) and pauses the backend until the
//! reported reset time instead.
//!
//! The pause is shared across processes through one file per backend,
//! `~/.gru/state/agent_quota_until_<backend>.txt`, holding a Unix epoch. A
//! worker that hits the quota writes it; `gru lab` reads it before claiming
//! new work for that backend, and `gru status` lists active pauses. As in
//! [`crate::shared_rate_limit`], writes are atomic (temp-file + rename) and no
//! locking is used: the worst case of a stale read is one extra session that
//! hits the quota and re-signals it.

use chrono::{DateTime, Datelike, Duration as ChronoDuration, Local, NaiveTime, TimeZone, Utc};
use once_cell::sync::Lazy;
use regex::Regex;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::workspace::Workspace;

/// Default pause when a quota message carries no reset time
/// (`[agent] quota_default_wait_mins`).
pub(crate) const DEFAULT_QUOTA_WAIT_MINS: u64 = 60;

/// Pauses claiming to end further out than this are treated as a parse
/// error or corruption. Weekly limits are the longest windows in practice.
const MAX_PAUSE_SECS: i64 = 8 * 24 * 60 * 60;

/// File-name prefix of the per-backend pause files in `~/.gru/state/`.
const PAUSE_FILE_PREFIX: &str = "agent_quota_until_";

/// A quota or usage-limit error reported by an agent backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QuotaExhaustion {
    /// The backend's message, trimmed.
    pub(crate) message: String,
    /// When the quota resets, if the message says.
    pub(crate) reset_at: Option<DateTime<Utc>>,
}

impl QuotaExhaustion {
    /// The time to pause until: the reported reset when it lies in the
    /// future (capped at [`MAX_PAUSE_SECS`]), otherwise `now + default_wait`.
    pub(crate) fn pause_until(
        &self,
        now: DateTime<Utc>,
        default_wait: ChronoDuration,
    ) -> DateTime<Utc> {
        match self.reset_at {
            Some(reset) if reset > now => reset.min(now + ChronoDuration::seconds(MAX_PAUSE_SECS)),
            _ => now + default_wait,
        }
    }
}

/// Phrases that mark a message as quota or usage-limit exhaustion, matched
/// case-insensitively. Kept specific so that ordinary failures (including
/// transient per-minute rate limits the CLIs retry themselves) aren't
/// mistaken for a quota that lasts hours.
static QUOTA_PATTERN: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?ix)
        quota\s+(?:has\s+been\s+)?(?:reached|exceeded|exhausted)   # agy: Individual quota reached
        | exceeded\s+(?:your\s+)?(?:current\s+)?quota              # OpenAI-style APIs
        | insufficient_quota
        | usage\s+limit\s+(?:has\s+been\s+)?(?:reached|exceeded|hit)  # claude: usage limit reached
        | reached\s+(?:your\s+)?usage\s+limit
        | hit\s+your\s+(?:\S+\s+)?limit                            # claude / codex: You've hit your (usage) limit
        | out\s+of\s+(?:extra\s+)?usage                             # claude: out of extra usage
        | \b(?:5-hour|five-hour|weekly|daily|session|opus|sonnet)\s+limit\s+reached
        ",
    )
    .expect("valid quota regex")
});

/// `Resets in 4h18m13s`, `try again in 2 days 3 hours`, `retry in 90s`.
///
/// Components may be glued together (`4h18m13s`), so only the last one must
/// end at a word boundary; that rejects `retry in 7 messages`.
static RELATIVE_RESET: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?:resets?|try\s+again|retry|available\s+again)\s+in\s+((?:\d+\s*(?:days?|d|hours?|hrs?|h|minutes?|mins?|m|seconds?|secs?|s)(?:[\s,]+(?:and\s+)?)?)*\d+\s*(?:days?|d|hours?|hrs?|h|minutes?|mins?|m|seconds?|secs?|s)\b)",
    )
    .expect("valid relative reset regex")
});

/// One `<number><unit>` component of a relative reset duration.
static DURATION_PART: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(\d+)\s*(days?|d|hours?|hrs?|h|minutes?|mins?|m|seconds?|secs?|s)")
        .expect("valid duration part regex")
});

/// Claude Code's legacy `Claude AI usage limit reached|<epoch>` form.
static EPOCH_RESET: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\|\s*(\d{10})\b").expect("valid epoch regex"));

/// `resets Oct 9, 10am`, `resets on Dec 12 at 3:30 pm` (weekly limits).
static DATED_RESET: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\breset(?:s)?\s+(?:on\s+)?(jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\.?\s+(\d{1,2})(?:st|nd|rd|th)?,?\s+(?:at\s+)?(\d{1,2})(?::(\d{2}))?\s*(am|pm)\b",
    )
    .expect("valid dated reset regex")
});

/// `resets Mon 3pm`, `resets on Friday at 9:00 am`.
static WEEKDAY_RESET: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\breset(?:s)?\s+(?:on\s+)?(mon|tue|wed|thu|fri|sat|sun)[a-z]*\.?,?\s+(?:at\s+)?(\d{1,2})(?::(\d{2}))?\s*(am|pm)\b",
    )
    .expect("valid weekday reset regex")
});

/// Slack added to wall-clock reset times so a slightly fast local clock
/// doesn't resume the Minion just before the provider's reset.
const CLOCK_RESET_SLACK_SECS: i64 = 60;

/// `resets 3pm`, `will reset at 9:30 pm`, `resets at 14:00`.
static CLOCK_RESET: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\breset(?:s)?\s+(?:at\s+)?(\d{1,2})(?::(\d{2}))?\s*(am|pm)?\b")
        .expect("valid clock reset regex")
});

/// Classifies `message` as quota/usage-limit exhaustion and extracts the
/// reset time when one is given. Returns `None` for any other error.
///
/// This is the shared implementation behind
/// [`crate::agent::AgentBackend::detect_quota_exhaustion`]; it recognizes the
/// formats used by every built-in backend.
pub(crate) fn detect_quota_exhaustion(
    message: &str,
    now: DateTime<Utc>,
) -> Option<QuotaExhaustion> {
    if !QUOTA_PATTERN.is_match(message) {
        return None;
    }
    Some(QuotaExhaustion {
        message: message.trim().to_string(),
        reset_at: parse_reset_time(message, now),
    })
}

/// Extracts a reset time from a quota message, trying (in order) a Unix
/// epoch, a relative duration, then a wall-clock time in the local zone.
pub(crate) fn parse_reset_time(message: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if let Some(caps) = EPOCH_RESET.captures(message) {
        if let Some(t) = caps[1]
            .parse::<i64>()
            .ok()
            .and_then(|secs| Utc.timestamp_opt(secs, 0).single())
        {
            return Some(t);
        }
    }

    // A message may wrap mid-phrase ("Resets in\n4h18m13s"), so match
    // against a whitespace-normalized copy.
    let normalized = message.split_whitespace().collect::<Vec<_>>().join(" ");

    if let Some(caps) = RELATIVE_RESET.captures(&normalized) {
        let mut total: i64 = 0;
        for part in DURATION_PART.captures_iter(&caps[1]) {
            let n: i64 = part[1].parse().ok()?;
            let unit = part[2].to_ascii_lowercase();
            let mult = match unit.chars().next()? {
                'd' => 86_400,
                'h' => 3_600,
                'm' => 60,
                _ => 1,
            };
            total = total.saturating_add(n.saturating_mul(mult));
        }
        if total > 0 {
            return Some(now + ChronoDuration::seconds(total.min(MAX_PAUSE_SECS)));
        }
    }

    let slack = ChronoDuration::seconds(CLOCK_RESET_SLACK_SECS);

    if let Some(caps) = DATED_RESET.captures(&normalized) {
        let month = month_number(&caps[1])?;
        let day: u32 = caps[2].parse().ok()?;
        let hour = hour_24(caps[3].parse().ok()?, Some(&caps[5]))?;
        let minute: u32 = caps.get(4).map_or(Some(0), |m| m.as_str().parse().ok())?;
        return next_local_date(month, day, hour, minute, now).map(|t| t + slack);
    }

    if let Some(caps) = WEEKDAY_RESET.captures(&normalized) {
        let weekday = weekday_number(&caps[1])?;
        let hour = hour_24(caps[2].parse().ok()?, Some(&caps[4]))?;
        let minute: u32 = caps.get(3).map_or(Some(0), |m| m.as_str().parse().ok())?;
        return next_local_weekday(weekday, hour, minute, now).map(|t| t + slack);
    }

    if let Some(caps) = CLOCK_RESET.captures(&normalized) {
        let minute: u32 = caps.get(2).map_or(Some(0), |m| m.as_str().parse().ok())?;
        // A bare number ("resets 3") is too ambiguous to trust; require
        // either am/pm or an HH:MM form.
        if caps.get(3).is_none() && caps.get(2).is_none() {
            return None;
        }
        let hour = hour_24(caps[1].parse().ok()?, caps.get(3).map(|m| m.as_str()))?;
        return next_local_time(hour, minute, now).map(|t| t + slack);
    }

    None
}

/// Converts a clock hour to 24-hour form. With `am`/`pm` the hour must be
/// 1–12; without, it must already be 0–23.
fn hour_24(hour: u32, ampm: Option<&str>) -> Option<u32> {
    match ampm.map(str::to_ascii_lowercase).as_deref() {
        Some(ampm) if (1..=12).contains(&hour) => {
            Some(hour % 12 + if ampm == "pm" { 12 } else { 0 })
        }
        Some(_) => None,
        None if hour < 24 => Some(hour),
        None => None,
    }
}

fn month_number(name: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let prefix = name.get(..3)?.to_ascii_lowercase();
    MONTHS
        .iter()
        .position(|m| *m == prefix)
        .map(|i| i as u32 + 1)
}

/// Days from Monday (0) to Sunday (6).
fn weekday_number(name: &str) -> Option<u32> {
    const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
    let prefix = name.get(..3)?.to_ascii_lowercase();
    DAYS.iter().position(|d| *d == prefix).map(|i| i as u32)
}

/// Resolves a local date and time to UTC, taking the earlier instant when a
/// DST change makes it ambiguous.
fn local_to_utc(date: chrono::NaiveDate, time: NaiveTime) -> Option<DateTime<Utc>> {
    Local
        .from_local_datetime(&date.and_time(time))
        .earliest()
        .map(|t| t.with_timezone(&Utc))
}

/// The next `month/day hour:minute` local time after `now` (this year or next).
fn next_local_date(
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let year = now.with_timezone(&Local).year();
    (year..=year + 1)
        .filter_map(|y| chrono::NaiveDate::from_ymd_opt(y, month, day))
        .filter_map(|date| local_to_utc(date, time))
        .find(|t| *t > now)
}

/// The next occurrence of `weekday hour:minute` local time after `now`.
fn next_local_weekday(
    weekday: u32,
    hour: u32,
    minute: u32,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let mut date = now.with_timezone(&Local).date_naive();
    for _ in 0..8 {
        if date.weekday().num_days_from_monday() == weekday {
            if let Some(t) = local_to_utc(date, time).filter(|t| *t > now) {
                return Some(t);
            }
        }
        date = date.succ_opt()?;
    }
    None
}

/// The next occurrence (strictly after `now`) of `hour:minute` local time.
///
/// Claude reports clock times in the user's zone; the zone name it sometimes
/// appends (e.g. `(America/Los_Angeles)`) is ignored, as Gru runs on the
/// same machine as the CLI.
fn next_local_time(hour: u32, minute: u32, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let mut date = now.with_timezone(&Local).date_naive();
    for _ in 0..3 {
        if let Some(t) = local_to_utc(date, time).filter(|t| *t > now) {
            return Some(t);
        }
        date = date.succ_opt()?;
    }
    None
}

// ---------------------------------------------------------------------------
// Shared per-backend pause state
// ---------------------------------------------------------------------------

/// Sanitize a backend name into a filesystem-safe file-name component.
fn sanitize_backend(backend: &str) -> String {
    backend
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn state_dir() -> Option<PathBuf> {
    Workspace::global().ok().map(|ws| ws.state().to_path_buf())
}

fn pause_path(dir: &Path, backend: &str) -> PathBuf {
    dir.join(format!(
        "{}{}.txt",
        PAUSE_FILE_PREFIX,
        sanitize_backend(backend)
    ))
}

/// Reads one pause file, removing it when expired, unparseable, or
/// implausibly far in the future.
fn read_pause_file(path: &Path, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let contents = fs::read_to_string(path).ok()?;
    let until = contents
        .trim()
        .parse::<i64>()
        .ok()
        .and_then(|secs| Utc.timestamp_opt(secs, 0).single());
    match until {
        Some(t) if t > now && (t - now).num_seconds() <= MAX_PAUSE_SECS => Some(t),
        _ => {
            let _ = fs::remove_file(path);
            None
        }
    }
}

fn paused_until_in(dir: &Path, backend: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    read_pause_file(&pause_path(dir, backend), now)
}

/// Records that `backend` is paused until `until`. Never shortens an
/// existing, later pause written by another process.
fn record_pause_in(dir: &Path, backend: &str, until: DateTime<Utc>, now: DateTime<Utc>) {
    if paused_until_in(dir, backend, now).is_some_and(|existing| existing >= until) {
        return;
    }
    let path = pause_path(dir, backend);
    let temp = path.with_extension(format!("txt.{}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        let mut file = fs::File::create(&temp)?;
        file.write_all(until.timestamp().to_string().as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, &path)
    })();
    if let Err(e) = result {
        log::warn!("Failed to record quota pause for {}: {}", backend, e);
        let _ = fs::remove_file(&temp);
    }
}

fn paused_backends_in(dir: &Path, now: DateTime<Utc>) -> Vec<(String, DateTime<Utc>)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(String, DateTime<Utc>)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let backend = name.strip_prefix(PAUSE_FILE_PREFIX)?.strip_suffix(".txt")?;
            let until = read_pause_file(&e.path(), now)?;
            Some((backend.to_string(), until))
        })
        .collect();
    out.sort();
    out
}

/// When `backend`'s quota pause ends, if one is active.
pub(crate) fn backend_paused_until(backend: &str) -> Option<DateTime<Utc>> {
    paused_until_in(&state_dir()?, backend, Utc::now())
}

/// Pauses `backend` until `until` for every Gru process on this machine.
pub(crate) fn record_backend_pause(backend: &str, until: DateTime<Utc>) {
    if let Some(dir) = state_dir() {
        record_pause_in(&dir, backend, until, Utc::now());
    }
}

/// All backends with an active pause, sorted by name.
pub(crate) fn paused_backends() -> Vec<(String, DateTime<Utc>)> {
    state_dir().map_or_else(Vec::new, |dir| paused_backends_in(&dir, Utc::now()))
}

/// The configured fallback pause for quota messages without a reset time.
pub(crate) fn default_quota_wait() -> ChronoDuration {
    let mins = crate::config::try_load_agent_config_lenient()
        .map_or(DEFAULT_QUOTA_WAIT_MINS, |c| c.agent.quota_default_wait_mins);
    ChronoDuration::minutes(
        i64::try_from(mins)
            .unwrap_or(i64::MAX / 60)
            .min(MAX_PAUSE_SECS / 60),
    )
}

/// Formats a pause end as local time plus the remaining duration, e.g.
/// `2026-12-08 15:04 PST (in 4h18m)`.
pub(crate) fn format_pause_until(until: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let remaining = (until - now).num_seconds().max(0);
    let (h, m) = (remaining / 3600, (remaining % 3600) / 60);
    let left = if h > 0 {
        format!("{}h{:02}m", h, m)
    } else {
        format!("{}m", m.max(1))
    };
    format!(
        "{} (in {})",
        until.with_timezone(&Local).format("%Y-%m-%d %H:%M %Z"),
        left
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 8, 12, 0, 0).unwrap()
    }

    #[test]
    fn test_agy_individual_quota_with_wrapped_reset() {
        let msg = "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in\n4h18m13s.";
        let q = detect_quota_exhaustion(msg, now()).expect("quota");
        assert_eq!(
            q.reset_at,
            Some(now() + ChronoDuration::seconds(4 * 3600 + 18 * 60 + 13))
        );
    }

    #[test]
    fn test_claude_legacy_epoch_form() {
        let q = detect_quota_exhaustion("Claude AI usage limit reached|1765220400", now())
            .expect("quota");
        assert_eq!(q.reset_at, Utc.timestamp_opt(1_765_220_400, 0).single());
    }

    #[test]
    fn test_claude_clock_form_resolves_to_next_local_occurrence() {
        let q = detect_quota_exhaustion(
            "5-hour limit reached ∙ resets 3pm (America/Los_Angeles)",
            now(),
        )
        .expect("quota");
        let reset = q.reset_at.expect("reset time");
        assert!(reset > now());
        assert!(reset <= now() + ChronoDuration::hours(25));
        let local = reset.with_timezone(&Local);
        assert_eq!((local.hour(), local.minute()), (15, 1)); // + clock slack
    }

    #[test]
    fn test_claude_will_reset_at_with_minutes() {
        let q = detect_quota_exhaustion(
            "Claude usage limit reached. Your limit will reset at 9:30 pm.",
            now(),
        )
        .expect("quota");
        let local = q.reset_at.expect("reset").with_timezone(&Local);
        assert_eq!((local.hour(), local.minute()), (21, 31)); // + clock slack
    }

    #[test]
    fn test_claude_hit_your_limit() {
        let q =
            detect_quota_exhaustion("You've hit your limit · resets 2am", now()).expect("quota");
        let local = q.reset_at.expect("reset").with_timezone(&Local);
        assert_eq!(local.hour(), 2);
    }

    #[test]
    fn test_codex_usage_limit_try_again_in_words() {
        let q = detect_quota_exhaustion(
            "You've hit your usage limit. Upgrade to Pro or try again in 2 days 3 hours 5 minutes.",
            now(),
        )
        .expect("quota");
        assert_eq!(
            q.reset_at,
            Some(now() + ChronoDuration::minutes(2 * 24 * 60 + 3 * 60 + 5))
        );
    }

    #[test]
    fn test_quota_without_reset_time() {
        let q = detect_quota_exhaustion(
            "You exceeded your current quota, please check your plan",
            now(),
        )
        .expect("quota");
        assert_eq!(q.reset_at, None);
        assert_eq!(
            q.pause_until(now(), ChronoDuration::minutes(60)),
            now() + ChronoDuration::minutes(60)
        );
    }

    #[test]
    fn test_non_quota_errors_are_not_classified() {
        for msg in [
            "rate limited",
            "Overloaded",
            "API Error: 500 internal server error",
            "Antigravity run ended with status ERROR",
            "context window exceeded",
            "The quota of tests passed",
        ] {
            assert_eq!(detect_quota_exhaustion(msg, now()), None, "{msg}");
        }
    }

    #[test]
    fn test_claude_weekly_dated_reset() {
        let q = detect_quota_exhaustion("Weekly limit reached ∙ resets Dec 12, 10am", now())
            .expect("quota");
        let local = q.reset_at.expect("reset").with_timezone(&Local);
        assert_eq!((local.month(), local.day(), local.hour()), (12, 12, 10));
        assert!(q.reset_at.unwrap() > now());
    }

    #[test]
    fn test_dated_reset_in_the_past_rolls_to_next_year() {
        let reset =
            parse_reset_time("usage limit reached, resets Jan 3 at 9:15 pm", now()).expect("reset");
        let local = reset.with_timezone(&Local);
        assert_eq!(
            (
                local.year(),
                local.month(),
                local.day(),
                local.hour(),
                local.minute()
            ),
            (2027, 1, 3, 21, 16)
        );
    }

    #[test]
    fn test_weekday_reset() {
        let reset =
            parse_reset_time("You've hit your limit · resets Mon 3pm", now()).expect("reset");
        assert!(reset > now() && reset <= now() + ChronoDuration::days(8));
        let local = reset.with_timezone(&Local);
        assert_eq!(local.weekday(), chrono::Weekday::Mon);
        assert_eq!(local.hour(), 15);
    }

    #[test]
    fn test_claude_out_of_extra_usage() {
        assert!(detect_quota_exhaustion("You're out of extra usage · resets 4pm", now()).is_some());
    }

    #[test]
    fn test_relative_reset_requires_time_unit_word() {
        assert_eq!(
            parse_reset_time("quota exceeded, retry in 7 messages", now()),
            None
        );
        assert_eq!(
            parse_reset_time("quota exceeded, retry in 90s", now()),
            Some(now() + ChronoDuration::seconds(90))
        );
    }

    #[test]
    fn test_informational_usage_limit_text_is_not_quota() {
        for msg in [
            "Approaching usage limit (80% used)",
            "See https://example.com/usage limits for details",
        ] {
            assert_eq!(detect_quota_exhaustion(msg, now()), None, "{msg}");
        }
    }

    #[test]
    fn test_bare_clock_number_is_ignored() {
        assert_eq!(
            parse_reset_time("usage limit reached, resets 3", now()),
            None
        );
    }

    #[test]
    fn test_pause_until_ignores_past_reset_and_caps_far_future() {
        let past = QuotaExhaustion {
            message: String::new(),
            reset_at: Some(now() - ChronoDuration::hours(1)),
        };
        assert_eq!(
            past.pause_until(now(), ChronoDuration::minutes(10)),
            now() + ChronoDuration::minutes(10)
        );
        let far = QuotaExhaustion {
            message: String::new(),
            reset_at: Some(now() + ChronoDuration::days(365)),
        };
        assert_eq!(
            far.pause_until(now(), ChronoDuration::minutes(10)),
            now() + ChronoDuration::seconds(MAX_PAUSE_SECS)
        );
    }

    #[test]
    fn test_pause_file_roundtrip_and_never_shortens() {
        let dir = tempfile::tempdir().unwrap();
        let later = now() + ChronoDuration::hours(4);
        let sooner = now() + ChronoDuration::hours(1);
        record_pause_in(dir.path(), "antigravity", later, now());
        record_pause_in(dir.path(), "antigravity", sooner, now());
        assert_eq!(
            paused_until_in(dir.path(), "antigravity", now()),
            Some(later)
        );
        assert_eq!(paused_until_in(dir.path(), "claude", now()), None);
        assert_eq!(
            paused_backends_in(dir.path(), now()),
            vec![("antigravity".to_string(), later)]
        );
        std::fs::remove_file(pause_path(dir.path(), "antigravity")).unwrap();
        assert_eq!(paused_until_in(dir.path(), "antigravity", now()), None);
    }

    #[test]
    fn test_expired_pause_file_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let until = now() + ChronoDuration::minutes(5);
        record_pause_in(dir.path(), "claude", until, now());
        let after = until + ChronoDuration::seconds(1);
        assert_eq!(paused_until_in(dir.path(), "claude", after), None);
        assert!(!pause_path(dir.path(), "claude").exists());
    }

    #[test]
    fn test_format_pause_until_shows_remaining() {
        let s = format_pause_until(now() + ChronoDuration::minutes(258), now());
        assert!(s.ends_with("(in 4h18m)"), "{s}");
    }
}

/// Each built-in backend's real quota message, fed through its own parser
/// and `detect_quota_exhaustion`.
#[cfg(test)]
mod backend_tests {
    use crate::agent::{AgentBackend, AgentEvent};
    use chrono::{Duration as ChronoDuration, Utc};

    /// Classifies the first `Error` event `line` produces, asserting there is one.
    fn quota_from_line(backend: &dyn AgentBackend, line: &str) -> Option<super::QuotaExhaustion> {
        let message = backend
            .parse_events(line)
            .into_iter()
            .find_map(|e| match e {
                AgentEvent::Error { message } => Some(message),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no Error event from {line}"));
        backend.detect_quota_exhaustion(&message)
    }

    fn assert_resets_in(q: &super::QuotaExhaustion, secs: i64) {
        let expected = Utc::now() + ChronoDuration::seconds(secs);
        let reset = q.reset_at.expect("reset time");
        assert!(
            (reset - expected).num_seconds().abs() <= 5,
            "reset {reset} not ~{expected}"
        );
    }

    #[test]
    fn test_antigravity_quota_result() {
        let b = crate::antigravity_backend::AntigravityBackend::new(None, None, None);
        let line = r#"{"event":"result","result":{"status":"ERROR","error":"⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in\n4h18m13s."}}"#;
        let q = quota_from_line(&b, line).expect("quota");
        assert_resets_in(&q, 4 * 3600 + 18 * 60 + 13);
    }

    #[test]
    fn test_antigravity_ordinary_error_is_not_quota() {
        let b = crate::antigravity_backend::AntigravityBackend::new(None, None, None);
        let line = r#"{"event":"result","result":{"status":"ERROR","error":"interrupted"}}"#;
        assert_eq!(quota_from_line(&b, line), None);
    }

    #[test]
    fn test_claude_usage_limit_result() {
        let b = crate::claude_backend::ClaudeBackend::new(None, None, None);
        let line = r#"{"type":"result","subtype":"success","is_error":true,"result":"Claude AI usage limit reached|1765220400"}"#;
        let q = quota_from_line(&b, line).expect("quota");
        assert_eq!(q.reset_at.map(|t| t.timestamp()), Some(1_765_220_400));
    }

    #[test]
    fn test_claude_api_error_is_not_quota() {
        let b = crate::claude_backend::ClaudeBackend::new(None, None, None);
        let line = r#"{"type":"stream_event","event":{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}}"#;
        assert_eq!(quota_from_line(&b, line), None);
    }

    #[test]
    fn test_codex_usage_limit_error() {
        let b = crate::codex_backend::CodexBackend::new(None, None);
        let line = r#"{"type":"error","error":{"type":"usage_limit_reached","message":"You've hit your usage limit. Upgrade to Pro or try again in 3 hours 20 minutes."}}"#;
        let q = quota_from_line(&b, line).expect("quota");
        assert_resets_in(&q, 3 * 3600 + 20 * 60);
    }

    #[test]
    fn test_pi_provider_quota_error() {
        let b = crate::pi_backend::PiBackend::new(None, None, None);
        let line = r#"{"type":"error","message":"429 You exceeded your current quota, please check your plan and billing details."}"#;
        let q = quota_from_line(&b, line).expect("quota");
        assert_eq!(q.reset_at, None);
    }
}
