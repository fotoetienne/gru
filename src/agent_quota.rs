//! Agent quota / usage-limit detection and cross-process pause state.
//!
//! Agent CLIs report an exhausted subscription quota as an ordinary error,
//! for example:
//!
//! ```text
//! ⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 4h18m13s.
//! Claude AI usage limit reached|1760000000
//! You've hit your usage limit. ... try again in 2 hours 13 minutes.
//! You've hit your 5-hour limit · resets 3:40am (America/New_York)
//! ```
//!
//! [`detect_quota_text`] recognizes these messages and pulls out the reset
//! time when one is given. The agent runner feeds it the agent's stderr,
//! non-JSON stdout lines, `AgentEvent::Error` messages, and structured error
//! records a backend exposes through `AgentBackend::quota_error_text`. Tool
//! output is never inspected, so an agent reading a file that mentions a
//! "usage limit" can't pause its own backend.
//!
//! When a run ends on a quota error, the runner records a pause in
//! `~/.gru/state/agent_quota/<backend>.json` (see [`record_pause`]). Every
//! Gru process on the machine reads the same file: `gru lab` stops claiming
//! work for the backend, auxiliary runs (auto-rebase, CI fixes) switch to a
//! fallback agent, and `gru status` lists the pause. Pauses are keyed by the
//! backend's `config_key()` ("claude", "antigravity", ...) because a quota
//! belongs to the account behind the CLI, which every profile on that
//! backend shares.

use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::workspace::Workspace;

/// Default pause when a quota message doesn't say when it resets
/// (overridable with `[agent] quota_default_pause_mins`).
pub(crate) const DEFAULT_QUOTA_PAUSE_MINS: u64 = 60;

/// Reset times further out than this are treated as a parse error and
/// replaced by the default pause. Covers weekly limits; resets given as a
/// calendar date may be further out (see [`MAX_DATED_PAUSE_SECS`]).
const MAX_PAUSE_SECS: i64 = 8 * 24 * 60 * 60;

/// Like [`MAX_PAUSE_SECS`], for resets given as a calendar date ("resets Jan
/// 15 at 9am"). Long enough for a monthly limit: a month and day are hard to
/// misparse, unlike a bare number or duration.
const MAX_DATED_PAUSE_SECS: i64 = 32 * 24 * 60 * 60;

/// Upper bound for `[agent] quota_default_pause_mins`.
pub(crate) const MAX_QUOTA_PAUSE_MINS: u64 = (MAX_PAUSE_SECS / 60) as u64;

/// Longest line kept as the "previous line" for split-message detection.
const MAX_PREV_LINE_LEN: usize = 500;

/// Lowercase phrases that mark a quota or usage-limit error.
///
/// Plain "rate limit" is deliberately absent: CLIs report short transient
/// 429s that way and retry them internally, and pausing a backend for an
/// hour over one would be worse than the failure itself.
const QUOTA_PHRASES: &[&str] = &[
    "quota reached",
    "quota exceeded",
    "quota exhausted",
    "exceeded your quota",
    "exceeded your current quota",
    "insufficient_quota",
    "usage limit",
    "hit your limit",
    "out of extra usage",
    "hour limit reached",
    "weekly limit reached",
    "session limit reached",
];

/// Window names accepted in "You've hit your <window> limit", besides
/// `<n>-hour` and `<n>-day`. An allowlist, so "hit your rate limit" (a
/// transient 429) and Claude's "hit your fast limit" (fast mode only) don't
/// pause the backend.
const LIMIT_WINDOWS: &[&str] = &["session", "daily", "weekly", "monthly"];

/// Lowercase phrases that mark a warning about an approaching limit rather
/// than an exhausted one ("Approaching usage limit · resets 3pm"). Lines
/// containing any of these never count as a quota error.
const NOT_YET_PHRASES: &[&str] = &["approaching", "nearing", "almost"];

/// Phrases that introduce a relative reset time ("Resets in 4h18m13s").
///
/// Order matters: markers here and in [`ABSOLUTE_MARKERS`] are tried in list
/// order, not by where they appear in the text, and relative markers before
/// absolute ones. A message with both "try again in 30s" and "resets in 4h"
/// takes "resets in", which names the quota reset rather than a request
/// retry. Keep the "reset" phrases first when adding markers.
const RELATIVE_MARKERS: &[&str] = &[
    "resets in",
    "reset in",
    "try again in",
    "retry in",
    "retry after",
    "available again in",
];

/// Phrases that introduce a wall-clock reset time ("resets 3pm",
/// "try again at 3:04 PM").
const ABSOLUTE_MARKERS: &[&str] = &[
    "resets at",
    "reset at",
    "try again at",
    "available again at",
    "resets",
];

/// A quota or usage-limit error reported by an agent CLI.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct QuotaExhausted {
    /// When the quota resets, if the message said.
    pub(crate) reset_at: Option<DateTime<Utc>>,
    /// The message that reported it (trimmed, possibly joined from two lines).
    pub(crate) message: String,
}

impl QuotaExhausted {
    /// The time to pause until: the reported reset time, or `now` plus the
    /// configured default pause when the message didn't give one.
    pub(crate) fn pause_until(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        self.reset_at.unwrap_or_else(|| now + default_pause())
    }
}

/// Returns the configured default pause (for messages without a reset time).
///
/// Read from config once per process and cached: it's only consulted after
/// a quota stop, and a config edit takes effect on the next run (for a
/// running `gru lab`, after it restarts).
pub(crate) fn default_pause() -> ChronoDuration {
    static MINS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let mins = *MINS.get_or_init(|| {
        crate::config::try_load_agent_config_lenient()
            .map(|c| c.agent.quota_default_pause_mins)
            .unwrap_or(DEFAULT_QUOTA_PAUSE_MINS)
            .clamp(1, MAX_QUOTA_PAUSE_MINS)
    });
    ChronoDuration::minutes(mins as i64)
}

/// Classifies `text` as a quota error, extracting the reset time if present.
#[cfg(test)]
pub(crate) fn detect_quota_text(text: &str) -> Option<QuotaExhausted> {
    detect_quota_text_at(text, Local::now())
}

/// [`detect_quota_text`] with an explicit clock, for tests.
pub(crate) fn detect_quota_text_at(text: &str, now: DateTime<Local>) -> Option<QuotaExhausted> {
    let lower = text.to_lowercase();
    if !(QUOTA_PHRASES.iter().any(|p| lower.contains(p)) || reports_window_limit_hit(&lower))
        || NOT_YET_PHRASES.iter().any(|p| lower.contains(p))
        || reports_partial_usage(&lower)
    {
        return None;
    }
    Some(QuotaExhausted {
        reset_at: parse_reset_time(text, now),
        message: text.trim().to_string(),
    })
}

/// Whether `lower` says a named usage window is exhausted ("You've hit your
/// 5-hour limit"). Requires "have hit", so "about to hit your weekly limit"
/// and "haven't hit your weekly limit" don't count.
fn reports_window_limit_hit(lower: &str) -> bool {
    const HIT: &str = " hit your ";
    lower.match_indices(HIT).any(|(i, _)| {
        let before = &lower[..i];
        if !["'ve", "’ve", "have"].iter().any(|h| before.ends_with(h)) {
            return false;
        }
        let Some((window, rest)) = lower[i + HIT.len()..].split_once(' ') else {
            return false;
        };
        let is_word_end = |r: &str| !r.starts_with(|c: char| c.is_alphanumeric());
        rest.strip_prefix("limit").is_some_and(is_word_end) && is_limit_window(window)
    })
}

/// Whether `word` names a usage window: one of [`LIMIT_WINDOWS`], `5-hour`,
/// `7-day`.
fn is_limit_window(word: &str) -> bool {
    LIMIT_WINDOWS.contains(&word)
        || word
            .strip_suffix("-hour")
            .or_else(|| word.strip_suffix("-day"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `lower` reports usage below 100% ("You've used 90% of your weekly
/// limit"), which is a warning. "100% of your" still counts as exhausted.
fn reports_partial_usage(lower: &str) -> bool {
    lower.match_indices("% of your").any(|(i, _)| {
        let digits: String = lower[..i]
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        digits.parse::<f64>().is_ok_and(|pct| pct < 100.0)
    })
}

/// Extracts a reset time from a quota message.
///
/// Recognizes Claude's legacy `usage limit reached|<epoch>` form, relative
/// durations ("resets in 4h18m13s", "try again in 2 hours 13 minutes") and
/// wall-clock times ("resets 3pm", "try again at 3:04 PM", "resets Thu 9am",
/// "resets Dec 22 at 7:28am"). Wall-clock times are read in the local time
/// zone (any zone name the CLI prints after them is ignored), and a time
/// without a day rolls over to tomorrow if already past. Returns `None` for
/// anything unparseable, in the past, or implausibly far out.
pub(crate) fn parse_reset_time(text: &str, now: DateTime<Local>) -> Option<DateTime<Utc>> {
    let now_utc = now.with_timezone(&Utc);
    let lower = text.to_lowercase();
    let within = |candidate: DateTime<Utc>, max_secs: i64| {
        let ahead = candidate.signed_duration_since(now_utc).num_seconds();
        (ahead > 0 && ahead <= max_secs).then_some(candidate)
    };
    let undated = parse_epoch_suffix(&lower)
        .or_else(|| {
            RELATIVE_MARKERS.iter().find_map(|marker| {
                let rest = after_marker(&lower, marker)?;
                now_utc.checked_add_signed(parse_duration_prefix(rest)?)
            })
        })
        .or_else(|| {
            ABSOLUTE_MARKERS.iter().find_map(|marker| {
                let rest = after_marker(&lower, marker)?;
                parse_clock_prefix(rest, now).or_else(|| parse_weekday_clock(rest, now))
            })
        });
    if let Some(candidate) = undated {
        return within(candidate, MAX_PAUSE_SECS);
    }
    let dated = ABSOLUTE_MARKERS
        .iter()
        .find_map(|marker| parse_date_clock(after_marker(&lower, marker)?, now))?;
    within(dated, MAX_DATED_PAUSE_SECS)
}

/// Returns the text after the first occurrence of `marker` in `lower`.
fn after_marker<'a>(lower: &'a str, marker: &str) -> Option<&'a str> {
    lower.find(marker).map(|i| &lower[i + marker.len()..])
}

/// Claude Code's legacy format: `Claude AI usage limit reached|1760000000`.
fn parse_epoch_suffix(lower: &str) -> Option<DateTime<Utc>> {
    let rest = after_marker(lower, "limit reached|")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    let mut epoch: i64 = digits.parse().ok()?;
    // Accept millisecond epochs too.
    if digits.len() >= 13 {
        epoch /= 1000;
    }
    Utc.timestamp_opt(epoch, 0).single()
}

/// Parses a leading duration such as `4h18m13s`, `2 hours 13 minutes`, or
/// `4 days, 2 hours and 5 min`. Stops at the first token that isn't a
/// `<number><unit>` pair; returns `None` if no pair was found or the total
/// exceeds `MAX_PAUSE_SECS` (checked before building the `Duration`, since
/// huge values overflow Chrono's ranges and its constructors panic).
fn parse_duration_prefix(text: &str) -> Option<ChronoDuration> {
    let mut chars = text.chars().peekable();
    let mut total_secs: i64 = 0;
    let mut found = false;
    loop {
        // Skip separators between components.
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() || c == ',' {
                chars.next();
            } else {
                break;
            }
        }
        // Allow "and" between components ("2 hours and 5 minutes").
        let lookahead: String = chars.clone().take(4).collect();
        if found && (lookahead == "and " || lookahead == "and\n") {
            for _ in 0..3 {
                chars.next();
            }
            continue;
        }
        let digits: String = std::iter::from_fn(|| chars.next_if(|c| c.is_ascii_digit())).collect();
        if digits.is_empty() {
            break;
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let unit: String =
            std::iter::from_fn(|| chars.next_if(|c| c.is_ascii_alphabetic())).collect();
        let multiplier = match unit.as_str() {
            "d" | "day" | "days" => 86_400,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            _ => break,
        };
        let n: i64 = digits.parse().ok()?;
        total_secs = total_secs.checked_add(n.checked_mul(multiplier)?)?;
        if total_secs > MAX_PAUSE_SECS {
            return None;
        }
        found = true;
    }
    found.then(|| ChronoDuration::seconds(total_secs))
}

/// Parses a leading wall-clock time such as `3pm`, `3:04 pm`, `3 p.m.` or
/// `15:00`, without tying it to a date. A bare number with neither minutes
/// nor am/pm is rejected as ambiguous.
fn parse_time_prefix(text: &str) -> Option<NaiveTime> {
    let text = text.trim_start();
    let hour_digits: String = text.chars().take_while(|c| c.is_ascii_digit()).collect();
    if hour_digits.is_empty() || hour_digits.len() > 2 {
        return None;
    }
    let mut hour: u32 = hour_digits.parse().ok()?;
    let mut rest = &text[hour_digits.len()..];

    let mut minute: u32 = 0;
    let mut has_minutes = false;
    if let Some(after_colon) = rest.strip_prefix(':') {
        let min_digits: String = after_colon
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if min_digits.len() != 2 {
            return None;
        }
        minute = min_digits.parse().ok()?;
        has_minutes = true;
        rest = &after_colon[2..];
    }

    let suffix = rest.trim_start();
    let meridiem = if suffix.starts_with("am") || suffix.starts_with("a.m") {
        Some(false)
    } else if suffix.starts_with("pm") || suffix.starts_with("p.m") {
        Some(true)
    } else {
        None
    };

    match meridiem {
        Some(pm) => {
            if !(1..=12).contains(&hour) {
                return None;
            }
            hour %= 12;
            if pm {
                hour += 12;
            }
        }
        None if !has_minutes => return None,
        None => {}
    }

    NaiveTime::from_hms_opt(hour, minute, 0)
}

/// Parses a leading wall-clock time (see [`parse_time_prefix`]) as its next
/// occurrence after `now` in local time.
fn parse_clock_prefix(text: &str, now: DateTime<Local>) -> Option<DateTime<Utc>> {
    let time = parse_time_prefix(text)?;
    let today = now.date_naive().and_time(time);
    // `earliest()` is `None` for a time in a DST spring-forward gap; the
    // caller then falls back to the default pause, which is fine.
    let mut candidate = Local.from_local_datetime(&today).earliest()?;
    if candidate <= now {
        let tomorrow = (now.date_naive() + ChronoDuration::days(1)).and_time(time);
        candidate = Local.from_local_datetime(&tomorrow).earliest()?;
    }
    Some(candidate.with_timezone(&Utc))
}

/// Parses `<weekday> <time>` (e.g. `mon 9am`, `friday, 3:30 pm`) as the next
/// such weekday at that local time, for weekly limits.
fn parse_weekday_clock(text: &str, now: DateTime<Local>) -> Option<DateTime<Utc>> {
    use chrono::Datelike;
    const DAYS: [(&str, chrono::Weekday); 7] = [
        ("mon", chrono::Weekday::Mon),
        ("tue", chrono::Weekday::Tue),
        ("wed", chrono::Weekday::Wed),
        ("thu", chrono::Weekday::Thu),
        ("fri", chrono::Weekday::Fri),
        ("sat", chrono::Weekday::Sat),
        ("sun", chrono::Weekday::Sun),
    ];
    let text = text.trim_start();
    let word: String = text
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    // A bare abbreviation or a full day name, not any word that happens to
    // start with one ("resets monthly" isn't Monday).
    const LONG_NAMES: &[&str] = &[
        "monday",
        "tuesday",
        "tues",
        "wednesday",
        "weds",
        "thursday",
        "thur",
        "thurs",
        "friday",
        "saturday",
        "sunday",
    ];
    if word.len() != 3 && !LONG_NAMES.contains(&word.as_str()) {
        return None;
    }
    let (_, weekday) = DAYS.iter().find(|(prefix, _)| word.starts_with(prefix))?;
    let rest = text[word.len()..].trim_start_matches([',', ' ', '.']);
    let time = parse_time_prefix(rest)?;
    let ahead = (weekday.num_days_from_monday() + 7 - now.weekday().num_days_from_monday()) % 7;
    let mut date = now.date_naive() + ChronoDuration::days(ahead as i64);
    // `None` in a DST gap; falls back to the default pause (see above).
    let mut candidate = Local.from_local_datetime(&date.and_time(time)).earliest()?;
    if candidate <= now {
        date += ChronoDuration::days(7);
        candidate = Local.from_local_datetime(&date.and_time(time)).earliest()?;
    }
    Some(candidate.with_timezone(&Utc))
}

/// Parses `<month> <day>[, <year>] [at] <time>` (e.g. `dec 22 at 7:28am`,
/// `jan 2, 2027, 9am`) in local time. Claude Code prints this form when the
/// reset is more than a day away. Without a year, a date already past is
/// read as next year's.
fn parse_date_clock(text: &str, now: DateTime<Local>) -> Option<DateTime<Utc>> {
    use chrono::Datelike;
    const MONTHS: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    const SEPARATORS: [char; 3] = [',', ' ', '.'];
    let leading_digits = |s: &str| s.chars().take_while(|c| c.is_ascii_digit()).count();

    let text = text.trim_start();
    let word_len = text.chars().take_while(|c| c.is_ascii_alphabetic()).count();
    let word = &text[..word_len];
    let month = MONTHS
        .iter()
        .position(|m| word == *m || word == &m[..3] || (*m == "september" && word == "sept"))?
        as u32
        + 1;

    let rest = text[word_len..].trim_start_matches(SEPARATORS);
    let (day, rest) = rest.split_at(leading_digits(rest));
    let day: u32 = day.parse().ok()?;

    let mut rest = rest.trim_start_matches(SEPARATORS);
    let mut year = None;
    if leading_digits(rest) == 4 {
        year = Some(rest[..4].parse::<i32>().ok()?);
        rest = rest[4..].trim_start_matches(SEPARATORS);
    }
    let rest = rest.strip_prefix("at ").unwrap_or(rest);
    let time = parse_time_prefix(rest)?;

    let on_year = |y: i32| {
        let date = chrono::NaiveDate::from_ymd_opt(y, month, day)?;
        // `None` in a DST gap; falls back to the default pause (see above).
        Local.from_local_datetime(&date.and_time(time)).earliest()
    };
    let candidate = match year {
        Some(y) => on_year(y)?,
        None => on_year(now.year())
            .filter(|c| *c > now)
            .or_else(|| on_year(now.year() + 1))?,
    };
    Some(candidate.with_timezone(&Utc))
}

/// Accumulates quota detections over one stream of text lines.
///
/// Remembers the previous line so a reset time wrapped onto the next line
/// ("... Resets in" / "4h18m13s.") still gets attached to the detection.
#[derive(Debug, Default)]
pub(crate) struct QuotaTracker {
    hit: Option<QuotaExhausted>,
    /// When a quota message was last seen (updated on every detection, not
    /// just the first). The runner compares it with the last stdout tool
    /// event, so a later repeat of the message must move it forward.
    hit_at: Option<std::time::Instant>,
    prev_line: Option<String>,
}

impl QuotaTracker {
    /// Feeds one line (or error message) of agent output.
    pub(crate) fn observe(&mut self, line: &str) {
        self.observe_at(line, Local::now());
    }

    fn observe_at(&mut self, line: &str, now: DateTime<Local>) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        if let Some(hit) = detect_quota_text_at(line, now) {
            self.merge(hit);
        } else if let (Some(hit), Some(prev)) = (self.hit.as_mut(), self.prev_line.as_deref()) {
            if hit.reset_at.is_none() {
                let joined = format!("{prev} {line}");
                if let Some(reset_at) = parse_reset_time(&joined, now) {
                    hit.reset_at = Some(reset_at);
                    hit.message = joined;
                }
            }
        }
        let mut prev = line.to_string();
        if prev.len() > MAX_PREV_LINE_LEN {
            let mut cut = MAX_PREV_LINE_LEN;
            while !prev.is_char_boundary(cut) {
                cut -= 1;
            }
            prev.truncate(cut);
        }
        self.prev_line = Some(prev);
    }

    /// Records a detection, preferring one that carries a reset time, and
    /// moves `hit_at` to now.
    pub(crate) fn merge(&mut self, hit: QuotaExhausted) {
        self.hit_at = Some(std::time::Instant::now());
        match &self.hit {
            Some(existing) if existing.reset_at.is_some() && hit.reset_at.is_none() => {}
            _ => self.hit = Some(hit),
        }
    }

    /// When a quota message was last seen, if there is a detection.
    pub(crate) fn hit_at(&self) -> Option<std::time::Instant> {
        self.hit.as_ref().and(self.hit_at)
    }

    /// Forgets any detection so far (the agent kept working after it).
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// The best detection seen so far.
    pub(crate) fn into_hit(self) -> Option<QuotaExhausted> {
        self.hit
    }
}

/// A recorded pause for one backend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct QuotaPause {
    /// When the pause ends.
    pub(crate) until: DateTime<Utc>,
    /// The quota message that caused it.
    #[serde(default)]
    pub(crate) message: String,
}

/// Replaces anything but ASCII alphanumerics, `-` and `_` with `_`.
fn sanitize_key(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn quota_dir() -> Option<PathBuf> {
    let ws = Workspace::global().ok()?;
    Some(ws.state().join("agent_quota"))
}

/// Records that `backend_key`'s quota is exhausted until `until`.
///
/// Doesn't shorten an existing pause: if another process already recorded a
/// later reset time, that one is kept. The read, compare and write happen
/// under a per-backend lock file (`<backend>.lock`), so concurrent recorders
/// can't overwrite a later reset with an earlier one. Readers don't lock:
/// the write is an atomic rename. Errors are logged and swallowed, as the
/// pause is a coordination signal only.
#[cfg(test)]
pub(crate) fn record_pause(backend_key: &str, until: DateTime<Utc>, message: &str) {
    let Some(dir) = quota_dir() else {
        log::debug!("Cannot resolve agent quota dir; not recording pause");
        return;
    };
    record_pause_logged(&dir, backend_key, until, message);
}

/// [`record_pause`] for async callers. The lock may retry with
/// `thread::sleep` for tens of seconds under contention, so the update runs
/// on Tokio's blocking pool instead of stalling a runtime worker. The
/// directory is resolved first, on the calling thread.
pub(crate) async fn record_pause_async(backend_key: &str, until: DateTime<Utc>, message: &str) {
    let Some(dir) = quota_dir() else {
        log::debug!("Cannot resolve agent quota dir; not recording pause");
        return;
    };
    let key = backend_key.to_string();
    let message = message.to_string();
    if let Err(e) = tokio::task::spawn_blocking(move || {
        record_pause_logged(&dir, &key, until, &message);
    })
    .await
    {
        log::warn!(
            "Failed to record quota pause for agent '{}': {}",
            backend_key,
            e
        );
    }
}

fn record_pause_logged(dir: &Path, backend_key: &str, until: DateTime<Utc>, message: &str) {
    if let Err(e) = record_pause_in(dir, backend_key, until, message, Utc::now()) {
        log::warn!(
            "Failed to record quota pause for agent '{}': {:#}",
            backend_key,
            e
        );
    }
}

fn record_pause_in(
    dir: &Path,
    backend_key: &str,
    until: DateTime<Utc>,
    message: &str,
    now: DateTime<Utc>,
) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    // Held until this function returns (dropping the file releases it).
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{}.lock", sanitize_key(backend_key))))?;
    crate::file_lock::lock_with_timeout(&lock)?;
    if let Some(existing) = read_pause_in(dir, backend_key, now) {
        if existing.until >= until {
            return Ok(());
        }
    }
    let path = dir.join(format!("{}.json", sanitize_key(backend_key)));
    let pause = QuotaPause {
        until,
        message: message.to_string(),
    };
    let json = serde_json::to_string(&pause)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    // Unique per process and per call, so concurrent writers in one process
    // (e.g. a CI fix and a review response) don't share a temp file.
    static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp = path.with_extension(format!("json.{}.{}.tmp", std::process::id(), seq));
    let result = (|| {
        let mut file = fs::File::create(&temp)?;
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Returns the active pause for `backend_key`, if any.
///
/// Expired or unreadable pause files are ignored but never deleted: a reader
/// can't tell whether another process just replaced the file with a fresh
/// pause, so deleting could erase it. There's one file per backend, and the
/// next recorded pause overwrites it.
pub(crate) fn paused_until(backend_key: &str) -> Option<QuotaPause> {
    read_pause_in(&quota_dir()?, backend_key, Utc::now())
}

fn read_pause_in(dir: &Path, backend_key: &str, now: DateTime<Utc>) -> Option<QuotaPause> {
    let path = dir.join(format!("{}.json", sanitize_key(backend_key)));
    let contents = fs::read_to_string(&path).ok()?;
    match serde_json::from_str::<QuotaPause>(&contents) {
        Ok(pause) if pause.until > now => Some(pause),
        _ => None,
    }
}

/// Lists every active pause as `(backend_key, pause)`, sorted by key.
pub(crate) fn list_pauses() -> Vec<(String, QuotaPause)> {
    quota_dir()
        .map(|dir| list_pauses_in(&dir, Utc::now()))
        .unwrap_or_default()
}

fn list_pauses_in(dir: &Path, now: DateTime<Utc>) -> Vec<(String, QuotaPause)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut pauses: Vec<(String, QuotaPause)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let key = name.strip_suffix(".json")?.to_string();
            let pause = read_pause_in(dir, &key, now)?;
            Some((key, pause))
        })
        .collect();
    pauses.sort_by(|a, b| a.0.cmp(&b.0));
    pauses
}

/// Formats a pause end time for humans, e.g. `14:05 (in 4h18m)`.
pub(crate) fn format_until(until: DateTime<Utc>) -> String {
    let local = until.with_timezone(&Local);
    let secs = until.signed_duration_since(Utc::now()).num_seconds().max(0);
    let (h, m) = (secs / 3600, (secs % 3600) / 60);
    let remaining = if h > 0 {
        format!("{h}h{m:02}m")
    } else {
        format!("{m}m")
    };
    format!("{} (in {})", local.format("%Y-%m-%d %H:%M %Z"), remaining)
}

/// Picks a different agent for an auxiliary run (auto-rebase conflict
/// resolution, CI fix) when `backend`'s quota is paused.
///
/// Uses `[agent] quota_fallback` if set, else `claude` (the agent these runs
/// used before per-Minion backends existed). Returns `None` when `backend`
/// isn't paused, when the fallback runs on the same backend, when the
/// fallback is paused too, when it can't be resolved, or when its executable
/// isn't installed (e.g. `quota_fallback` unset and only Pi or agy present)
/// — callers then use the Minion's own backend, so these runs defer for the
/// reset instead of failing to spawn.
pub(crate) fn aux_fallback_backend(
    backend: &dyn crate::agent::AgentBackend,
) -> Option<Box<dyn crate::agent::AgentBackend>> {
    let config = crate::config::try_load_agent_config_lenient();
    let name = config
        .as_ref()
        .and_then(|c| c.agent.quota_fallback.clone())
        .unwrap_or_else(|| crate::agent_registry::DEFAULT_AGENT.to_string());
    aux_fallback_with(
        backend,
        &name,
        |n| crate::agent_registry::resolve_agent_with_config(n, config.as_ref()),
        |key| paused_until(key).map(|p| p.until),
        backend_executable_available,
    )
}

/// Whether the CLI of agent `name` (a built-in backend or profile) can be
/// found. `false` if the name doesn't resolve.
pub(crate) fn agent_executable_available(
    name: &str,
    config: Option<&crate::config::LabConfig>,
) -> bool {
    crate::agent_registry::resolve_agent_with_config(name, config)
        .map(|r| backend_executable_available(&*r.backend))
        .unwrap_or(false)
}

/// Whether `backend`'s CLI can be found: its configured binary as a path,
/// or by name on `$PATH`. Resolving a backend doesn't check this.
fn backend_executable_available(backend: &dyn crate::agent::AgentBackend) -> bool {
    let cmd = backend.build_oneshot_command(std::path::Path::new("."), "", "github.com");
    which::which(cmd.as_std().get_program()).is_ok()
}

/// Pure core of [`aux_fallback_backend`] with injected agent resolution and
/// pause lookup.
fn aux_fallback_with(
    backend: &dyn crate::agent::AgentBackend,
    fallback_name: &str,
    resolve: impl Fn(&str) -> anyhow::Result<crate::agent_registry::ResolvedAgent>,
    pause_end: impl Fn(&str) -> Option<DateTime<Utc>>,
    is_available: impl Fn(&dyn crate::agent::AgentBackend) -> bool,
) -> Option<Box<dyn crate::agent::AgentBackend>> {
    let until = pause_end(backend.config_key())?;
    let resolved = match resolve(fallback_name) {
        Ok(r) => r,
        Err(e) => {
            log::warn!(
                "Agent '{}' is paused (quota) but fallback agent '{}' failed to resolve: {:#}",
                backend.config_key(),
                fallback_name,
                e
            );
            return None;
        }
    };
    let fallback_key = resolved.backend.config_key();
    if fallback_key == backend.config_key() || pause_end(fallback_key).is_some() {
        return None;
    }
    if !is_available(&*resolved.backend) {
        log::warn!(
            "Agent '{}' is paused (quota) but fallback agent '{}' isn't installed; \
             waiting for the reset",
            backend.config_key(),
            fallback_name
        );
        return None;
    }
    log::info!(
        "Agent '{}' is paused until {} (quota); using fallback agent '{}' for this run",
        backend.config_key(),
        format_until(until),
        fallback_name
    );
    Some(resolved.backend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;

    fn at(h: u32, m: u32) -> DateTime<Local> {
        let naive = chrono::NaiveDate::from_ymd_opt(2026, 6, 15)
            .unwrap()
            .and_hms_opt(h, m, 0)
            .unwrap();
        Local.from_local_datetime(&naive).earliest().unwrap()
    }

    fn secs_until(hit: &QuotaExhausted, now: DateTime<Local>) -> i64 {
        hit.reset_at
            .unwrap()
            .signed_duration_since(now.with_timezone(&Utc))
            .num_seconds()
    }

    #[test]
    fn antigravity_individual_quota_with_relative_reset() {
        let now = at(10, 0);
        let msg = "⚠ Individual quota reached. Please upgrade your subscription to increase \
                   your limits. Resets in 4h18m13s.";
        let hit = detect_quota_text_at(msg, now).expect("quota detected");
        assert_eq!(secs_until(&hit, now), 4 * 3600 + 18 * 60 + 13);
        assert!(hit.message.contains("Individual quota reached"));
    }

    #[test]
    fn claude_legacy_epoch_format() {
        let now = at(10, 0);
        let epoch = now.with_timezone(&Utc).timestamp() + 7200;
        let hit = detect_quota_text_at(&format!("Claude AI usage limit reached|{epoch}"), now)
            .expect("quota detected");
        assert_eq!(hit.reset_at.unwrap().timestamp(), epoch);
    }

    #[test]
    fn claude_clock_time_formats() {
        let now = at(10, 0);
        for msg in [
            "5-hour limit reached ∙ resets 3pm",
            "You've hit your limit · resets 3pm (America/Los_Angeles)",
            "Claude usage limit reached. Your limit will reset at 3pm (Europe/London).",
            "Weekly limit reached ∙ resets 3:00 PM",
        ] {
            let hit = detect_quota_text_at(msg, now).unwrap_or_else(|| panic!("{msg}"));
            let local = hit.reset_at.unwrap().with_timezone(&Local);
            assert_eq!((local.hour(), local.minute()), (15, 0), "{msg}");
        }
    }

    #[test]
    fn claude_named_window_limits() {
        let now = at(1, 0);
        for msg in [
            "You've hit your 5-hour limit · resets 3:40am (America/New_York)",
            "You’ve hit your 5-hour limit · resets 3:40am (America/New_York)",
            "You've hit your weekly limit · resets 3:40am (America/New_York)",
            "You've hit your session limit · resets 3:40am (America/New_York)",
            "You have hit your 7-day limit. Resets at 3:40am",
        ] {
            let hit = detect_quota_text_at(msg, now).unwrap_or_else(|| panic!("{msg}"));
            let local = hit.reset_at.unwrap().with_timezone(&Local);
            assert_eq!((local.hour(), local.minute()), (3, 40), "{msg}");
        }
        assert!(detect_quota_text_at("You've hit your weekly limit", now).is_some());
    }

    #[test]
    fn other_hit_your_limit_wordings_are_ignored() {
        let now = at(10, 0);
        for msg in [
            "You've hit your rate limit, retrying in 5s",
            "You've hit your fast limit",
            "You're about to hit your weekly limit · resets 3pm",
            "You haven't hit your weekly limit",
            "You've almost hit your 5-hour limit · resets 3pm",
            "You've hit your weekly limiter",
            "You've hit your -hour limit",
            "You've hit your ",
        ] {
            assert!(detect_quota_text_at(msg, now).is_none(), "{msg}");
        }
    }

    #[test]
    fn monthly_limit_with_date_reset() {
        let on = |y, mo, d, h| {
            let naive = chrono::NaiveDate::from_ymd_opt(y, mo, d)
                .unwrap()
                .and_hms_opt(h, 0, 0)
                .unwrap();
            Local.from_local_datetime(&naive).earliest().unwrap()
        };
        let now = on(2026, 12, 19, 10);
        let msg = "You've hit your monthly limit · resets Jan 15 at 9am";
        let hit = detect_quota_text_at(msg, now).unwrap();
        assert_eq!(hit.reset_at.unwrap(), on(2027, 1, 15, 9));

        // Over a month out is implausible, and resets without a calendar
        // date keep the shorter cap.
        for msg in [
            "You've hit your monthly limit · resets Feb 15 at 9am",
            "You've hit your monthly limit. Resets in 27 days.",
        ] {
            let hit = detect_quota_text_at(msg, now).unwrap();
            assert_eq!(hit.reset_at, None, "{msg}");
        }
    }

    #[test]
    fn weekly_limit_with_date_reset() {
        let expect = |y, mo, d, h, mi| {
            let naive = chrono::NaiveDate::from_ymd_opt(y, mo, d)
                .unwrap()
                .and_hms_opt(h, mi, 0)
                .unwrap();
            Local.from_local_datetime(&naive).earliest().unwrap()
        };
        // 2026-06-15, 10:00.
        let now = at(10, 0);
        for (msg, want) in [
            (
                "You've hit your weekly limit · resets Jun 18 at 7:28am (America/New_York)",
                expect(2026, 6, 18, 7, 28),
            ),
            (
                "You've hit your weekly limit · resets June 18, 9pm",
                expect(2026, 6, 18, 21, 0),
            ),
        ] {
            let hit = detect_quota_text_at(msg, now).unwrap_or_else(|| panic!("{msg}"));
            assert_eq!(hit.reset_at.unwrap(), want, "{msg}");
        }

        // Across the year boundary, with and without a year.
        let now = expect(2026, 12, 30, 10, 0);
        for msg in [
            "You've hit your weekly limit · resets Jan 2 at 9am",
            "You've hit your weekly limit · resets Jan 2, 2027, 9am",
        ] {
            let hit = detect_quota_text_at(msg, now).unwrap();
            assert_eq!(hit.reset_at.unwrap(), expect(2027, 1, 2, 9, 0), "{msg}");
        }

        // Invalid, past or implausibly far dates use the default pause.
        for msg in [
            "You've hit your weekly limit · resets Feb 31 at 9am",
            "You've hit your weekly limit · resets Dec 29 at 9am",
            "You've hit your weekly limit · resets Jan 2",
            "You've hit your weekly limit · resets Janet 2 at 9am",
        ] {
            let hit = detect_quota_text_at(msg, now).unwrap();
            assert_eq!(hit.reset_at, None, "{msg}");
        }
    }

    #[test]
    fn clock_time_already_past_rolls_to_tomorrow() {
        let now = at(16, 0);
        let hit = detect_quota_text_at("5-hour limit reached ∙ resets 3pm", now).unwrap();
        assert_eq!(secs_until(&hit, now), 23 * 3600);
    }

    #[test]
    fn codex_usage_limit_formats() {
        let now = at(10, 0);
        let hit = detect_quota_text_at(
            "You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/pricing) or \
             try again in 2 hours 13 minutes.",
            now,
        )
        .unwrap();
        assert_eq!(secs_until(&hit, now), 2 * 3600 + 13 * 60);

        let hit = detect_quota_text_at(
            "You've hit your usage limit. Try again in 4 days, 2 hours and 5 minutes.",
            now,
        )
        .unwrap();
        assert_eq!(secs_until(&hit, now), 4 * 86400 + 2 * 3600 + 5 * 60);

        let hit = detect_quota_text_at("You've hit your usage limit. Try again at 3:04 PM.", now)
            .unwrap();
        let local = hit.reset_at.unwrap().with_timezone(&Local);
        assert_eq!((local.hour(), local.minute()), (15, 4));
    }

    #[test]
    fn provider_quota_without_reset_time() {
        let now = at(10, 0);
        let hit = detect_quota_text_at(
            "429 You exceeded your current quota, please check your plan and billing details.",
            now,
        )
        .unwrap();
        assert_eq!(hit.reset_at, None);
    }

    #[test]
    fn non_quota_errors_are_ignored() {
        let now = at(10, 0);
        for msg in [
            "rate limited",
            "API Error: 500 Internal Server Error",
            "Connection reset by peer",
            "error: could not compile `gru`",
            "",
        ] {
            assert!(detect_quota_text_at(msg, now).is_none(), "{msg}");
        }
    }

    #[test]
    fn implausible_or_past_reset_times_are_dropped() {
        let now = at(10, 0);
        let past = now.with_timezone(&Utc).timestamp() - 60;
        let hit =
            detect_quota_text_at(&format!("Claude AI usage limit reached|{past}"), now).unwrap();
        assert_eq!(hit.reset_at, None);

        let hit = detect_quota_text_at("Quota exceeded. Resets in 30 days.", now).unwrap();
        assert_eq!(hit.reset_at, None);

        // Values that fit in i64 seconds but overflow Chrono's date range
        // fall back to the default pause instead of panicking.
        for msg in [
            "Quota exceeded. Resets in 10000000000000s",
            "Quota exceeded. Resets in 9223372036854775807s",
            "Quota exceeded. Resets in 100000000000 days",
        ] {
            let hit = detect_quota_text_at(msg, now).unwrap();
            assert_eq!(hit.reset_at, None, "{msg}");
        }
    }

    #[test]
    fn approaching_limit_warnings_are_ignored() {
        let now = at(10, 0);
        for msg in [
            "Approaching usage limit · resets 3pm",
            "You've used 90% of your weekly limit reached soon",
            "Nearing your usage limit",
            "You've used 99.5% of your usage limit",
        ] {
            assert!(detect_quota_text_at(msg, now).is_none(), "{msg}");
        }
    }

    #[test]
    fn full_usage_percentage_counts_as_exhausted() {
        let now = at(10, 0);
        let hit = detect_quota_text_at(
            "You've used 100% of your weekly usage limit. Resets in 2h.",
            now,
        )
        .expect("100% is exhausted");
        assert!(hit.reset_at.is_some());
    }

    #[test]
    fn weekly_limit_with_weekday_reset() {
        use chrono::Datelike;
        // 2026-06-15 is a Monday.
        let now = at(10, 0);
        let hit = detect_quota_text_at("Weekly limit reached ∙ resets Thu 9am", now).unwrap();
        let local = hit.reset_at.unwrap().with_timezone(&Local);
        assert_eq!(local.weekday(), chrono::Weekday::Thu);
        assert_eq!((local.hour(), local.minute()), (9, 0));
        assert_eq!(secs_until(&hit, now), 3 * 86400 - 3600);

        // Same weekday, time already past: next week.
        let hit = detect_quota_text_at("Weekly limit reached ∙ resets Mon 9am", now).unwrap();
        assert_eq!(secs_until(&hit, now), 7 * 86400 - 3600);
    }

    /// In US time zones 2:30am doesn't exist on 2026-03-08. With that day as
    /// tomorrow or today, resets on a later day must still parse. (In zones
    /// without that gap this is an ordinary parse.)
    #[test]
    fn dst_gap_before_the_reset_day_is_harmless() {
        let on = |d, h, mi| {
            let naive = chrono::NaiveDate::from_ymd_opt(2026, 3, d)
                .unwrap()
                .and_hms_opt(h, mi, 0)
                .unwrap();
            Local.from_local_datetime(&naive).earliest().unwrap()
        };
        for now in [on(7, 12, 0), on(8, 0, 30), on(8, 12, 0)] {
            for msg in [
                "You've hit your weekly limit · resets Mar 12 at 2:30am",
                "Weekly limit reached ∙ resets Thu 2:30am",
            ] {
                let hit = detect_quota_text_at(msg, now).unwrap();
                let want = Some(on(12, 2, 30).to_utc());
                assert_eq!(hit.reset_at, want, "{msg} at {now}");
            }
        }
    }

    #[test]
    fn words_starting_with_a_day_name_are_not_weekdays() {
        let now = at(10, 0);
        let hit = detect_quota_text_at("Usage limit reached; resets monthly 9am", now).unwrap();
        assert_eq!(hit.reset_at, None);
        let hit = detect_quota_text_at("Usage limit reached; resets Thursday 9am", now).unwrap();
        assert!(hit.reset_at.is_some());
    }

    #[test]
    fn ambiguous_bare_number_is_not_a_clock_time() {
        let now = at(10, 0);
        let hit = detect_quota_text_at("usage limit reached, resets 5", now).unwrap();
        assert_eq!(hit.reset_at, None);
    }

    #[test]
    fn tracker_joins_reset_time_wrapped_onto_next_line() {
        let now = at(10, 0);
        let mut tracker = QuotaTracker::default();
        tracker.observe_at(
            "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in",
            now,
        );
        tracker.observe_at("4h18m13s.", now);
        let hit = tracker.into_hit().unwrap();
        assert_eq!(secs_until(&hit, now), 4 * 3600 + 18 * 60 + 13);
    }

    #[test]
    fn tracker_keeps_detection_with_reset_time() {
        let now = at(10, 0);
        let mut tracker = QuotaTracker::default();
        tracker.observe_at("Usage limit reached. Resets in 2h.", now);
        tracker.observe_at("Usage limit reached.", now);
        let hit = tracker.into_hit().unwrap();
        assert_eq!(secs_until(&hit, now), 7200);
    }

    #[test]
    fn tracker_without_quota_lines_has_no_hit() {
        let mut tracker = QuotaTracker::default();
        tracker.observe("Resets in 4h");
        tracker.observe("all good");
        assert!(tracker.into_hit().is_none());
    }

    #[test]
    fn record_and_read_pause_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let until = now + ChronoDuration::hours(2);
        record_pause_in(tmp.path(), "antigravity", until, "quota", now).unwrap();
        let pause = read_pause_in(tmp.path(), "antigravity", now).unwrap();
        assert_eq!(pause.until.timestamp(), until.timestamp());
        assert_eq!(pause.message, "quota");
        assert!(read_pause_in(tmp.path(), "claude", now).is_none());
    }

    #[test]
    fn concurrent_recorders_keep_the_latest_reset() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let handles: Vec<_> = (1..=16)
            .map(|i| {
                let dir = tmp.path().to_path_buf();
                std::thread::spawn(move || {
                    record_pause_in(&dir, "codex", now + ChronoDuration::minutes(i), "q", now)
                        .unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let pause = read_pause_in(tmp.path(), "codex", now).unwrap();
        assert_eq!(pause.until, now + ChronoDuration::minutes(16));
        // Only the pause file is listed, not the lock file.
        assert_eq!(list_pauses_in(tmp.path(), now).len(), 1);
    }

    #[test]
    fn record_pause_never_shortens_existing_pause() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let later = now + ChronoDuration::hours(4);
        record_pause_in(tmp.path(), "claude", later, "first", now).unwrap();
        record_pause_in(
            tmp.path(),
            "claude",
            now + ChronoDuration::hours(1),
            "x",
            now,
        )
        .unwrap();
        let pause = read_pause_in(tmp.path(), "claude", now).unwrap();
        assert_eq!(pause.until.timestamp(), later.timestamp());
        assert_eq!(pause.message, "first");

        let even_later = now + ChronoDuration::hours(6);
        record_pause_in(tmp.path(), "claude", even_later, "second", now).unwrap();
        let pause = read_pause_in(tmp.path(), "claude", now).unwrap();
        assert_eq!(pause.until.timestamp(), even_later.timestamp());
    }

    #[test]
    fn expired_pause_is_ignored_but_kept_on_read() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        record_pause_in(
            tmp.path(),
            "codex",
            now + ChronoDuration::minutes(5),
            "q",
            now,
        )
        .unwrap();
        let later = now + ChronoDuration::minutes(10);
        assert!(read_pause_in(tmp.path(), "codex", later).is_none());
        assert!(list_pauses_in(tmp.path(), later).is_empty());
        // Not deleted: a reader could otherwise erase a fresh pause another
        // process wrote in between.
        assert!(tmp.path().join("codex.json").exists());
        // A new pause replaces the expired file.
        record_pause_in(
            tmp.path(),
            "codex",
            later + ChronoDuration::minutes(5),
            "q2",
            later,
        )
        .unwrap();
        assert_eq!(
            read_pause_in(tmp.path(), "codex", later).unwrap().message,
            "q2"
        );
    }

    #[test]
    fn list_pauses_returns_active_sorted() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        record_pause_in(tmp.path(), "pi", now + ChronoDuration::hours(1), "a", now).unwrap();
        record_pause_in(
            tmp.path(),
            "claude",
            now + ChronoDuration::hours(2),
            "b",
            now,
        )
        .unwrap();
        fs::write(tmp.path().join("garbage.json"), "not json").unwrap();
        let keys: Vec<String> = list_pauses_in(tmp.path(), now)
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(keys, vec!["claude", "pi"]);
    }

    fn resolve_builtin(name: &str) -> anyhow::Result<crate::agent_registry::ResolvedAgent> {
        crate::agent_registry::resolve_agent_with_config(name, None)
    }

    #[test]
    fn aux_fallback_only_when_backend_paused() {
        let agy = crate::antigravity_backend::AntigravityBackend::new(None, None, None);
        let later = Utc::now() + ChronoDuration::hours(1);

        // Not paused: keep the Minion's own backend.
        assert!(aux_fallback_with(&agy, "claude", resolve_builtin, |_| None, |_| true).is_none());

        // Paused: switch to the fallback.
        let paused_agy = |k: &str| (k == "antigravity").then_some(later);
        let fb = aux_fallback_with(&agy, "claude", resolve_builtin, paused_agy, |_| true).unwrap();
        assert_eq!(fb.config_key(), "claude");

        // Fallback paused too, or on the same backend: no switch.
        assert!(
            aux_fallback_with(&agy, "claude", resolve_builtin, |_| Some(later), |_| true).is_none()
        );
        assert!(
            aux_fallback_with(&agy, "antigravity", resolve_builtin, paused_agy, |_| true).is_none()
        );

        // Unknown fallback: no switch.
        assert!(aux_fallback_with(&agy, "nope", resolve_builtin, paused_agy, |_| true).is_none());

        // Fallback not installed: no switch, so the run defers for the reset.
        assert!(
            aux_fallback_with(&agy, "claude", resolve_builtin, paused_agy, |_| false).is_none()
        );
    }

    #[test]
    fn backend_executable_availability_checks_the_configured_binary() {
        let missing = crate::claude_backend::ClaudeBackend::new(
            None,
            Some("/nonexistent/gru-test-claude".into()),
            None,
        );
        assert!(!backend_executable_available(&missing));
        let present = crate::claude_backend::ClaudeBackend::new(None, Some("/bin/sh".into()), None);
        assert!(backend_executable_available(&present));
    }

    #[test]
    fn global_pause_helpers_use_workspace_state_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        assert!(paused_until("antigravity").is_none());
        record_pause(
            "antigravity",
            Utc::now() + ChronoDuration::hours(1),
            "quota",
        );
        assert!(paused_until("antigravity").is_some());
        assert_eq!(list_pauses().len(), 1);
    }
}
