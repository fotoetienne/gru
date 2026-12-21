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
//! You've hit your Opus limit · resets Dec 22 at 7:28am (America/New_York)
//! ```
//!
//! [`detect_quota_text`] recognizes these messages and pulls out the reset
//! time when one is given. The agent runner feeds it the agent's stderr,
//! non-JSON stdout lines, `AgentEvent::Error` messages, and structured error
//! records a backend exposes through `AgentBackend::quota_error_text`. A
//! backend can also report a limit directly (`AgentBackend::quota_limit`),
//! which is preferred over the message text. Tool output is never inspected,
//! so an agent reading a file that mentions a "usage limit" can't pause its
//! own backend.
//!
//! When a run ends on a quota error, the runner records a pause under
//! `~/.gru/state/agent_quota/` (see [`record_quota_async`]). Every Gru process
//! on the machine reads the same files: `gru lab` stops claiming work for the
//! agent, auxiliary runs (auto-rebase, CI fixes) switch to a fallback agent,
//! and `gru status` lists the pauses.
//!
//! A pause covers one backend and binary (see [`QuotaTarget`]): a quota
//! belongs to the account behind the CLI, and a profile whose `binary` is a
//! wrapper may use another login. A general limit (5-hour, weekly, monthly)
//! pauses every model there; a per-model limit ("your Opus limit") pauses
//! only agents that use that model.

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

/// Claude model families that have their own usage limit ("You've hit your
/// Opus limit"). An allowlist for the same reason as [`LIMIT_WINDOWS`].
const MODEL_FAMILIES: &[&str] = &["opus", "sonnet", "haiku", "fable"];

/// Prefix of a pause's `model` that names an agent's `model` setting rather
/// than a family. Keeps a pause on agents set to `sonnet` apart from one on
/// every Sonnet model.
const SETTING_PREFIX: &str = "setting:";

/// The `model` setting recorded for agents without one, whose CLI picks its
/// own default.
const DEFAULT_MODEL: &str = "default";

/// Lowercase phrases that mark a message as something other than an exhausted
/// quota: a warning about an approaching limit ("Approaching usage limit ·
/// resets 3pm"), or Claude Code's transient 429 ("Server is temporarily
/// limiting requests (not your usage limit)"). Lines containing any of these
/// never count as a quota error.
const NOT_EXHAUSTED_PHRASES: &[&str] =
    &["approaching", "nearing", "almost", "not your usage limit"];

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

/// The account and model an agent runs on, as far as Gru can tell from its
/// config: what quota pauses are matched against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaTarget {
    /// Backend `config_key()` ("claude", "antigravity", ...).
    pub(crate) backend: String,
    /// The CLI binary as configured. Compared as written, so `claude` and
    /// its full path count as different binaries.
    pub(crate) binary: String,
    /// The configured model, or `None` when the CLI picks its default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
}

impl QuotaTarget {
    /// The target `backend`'s runs use.
    pub(crate) fn of(backend: &dyn crate::agent::AgentBackend) -> Self {
        Self {
            backend: backend.config_key().to_string(),
            binary: backend.binary().to_string(),
            model: backend.model().map(str::to_string),
        }
    }

    /// The `model` setting as recorded in a pause.
    fn model_setting(&self) -> String {
        let model = self.model.as_deref().unwrap_or(DEFAULT_MODEL);
        format!("{SETTING_PREFIX}{}", model.to_lowercase())
    }

    /// The model family the configured model belongs to. `None` when unknown:
    /// no model configured, or a name that isn't one family (`opusplan`).
    fn model_family(&self) -> Option<&'static str> {
        let model = self.model.as_deref()?.to_lowercase();
        let mut found = MODEL_FAMILIES.iter().filter(|family| {
            model
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word == **family)
        });
        let family = found.next()?;
        found.next().is_none().then_some(*family)
    }

    /// The models whose pauses apply to this target: `None` (every model),
    /// its family, and its `model` setting.
    fn pause_models(&self) -> Vec<Option<String>> {
        let mut models = vec![None, Some(self.model_setting())];
        if let Some(family) = self.model_family() {
            models.push(Some(family.to_string()));
        }
        models
    }

    /// The models to pause when this target's run stops on a limit for
    /// `limit_model` (`None`: a general limit).
    ///
    /// A per-model limit pauses that family. If this target isn't known to
    /// use the family (no model configured, `opusplan`), agents with the same
    /// `model` setting are paused too: the run just showed that the setting
    /// depends on the limited model, and would otherwise be restarted before
    /// the reset.
    fn models_to_pause(&self, limit_model: Option<&str>) -> Vec<Option<String>> {
        let Some(limited) = limit_model else {
            return vec![None];
        };
        let mut models = vec![Some(limited.to_string())];
        if self.model_family() != Some(limited) {
            models.push(Some(self.model_setting()));
        }
        models
    }

    /// Whether an agent on this target can stand in for one on `paused`,
    /// given that it isn't paused itself.
    ///
    /// On the same account, only an agent whose model is known qualifies: an
    /// unset model may well be the one that just ran out.
    fn can_replace(&self, paused: &QuotaTarget) -> bool {
        self.backend != paused.backend
            || self.binary != paused.binary
            || self.model_family().is_some()
    }
}

impl std::fmt::Display for QuotaTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (binary: {}", self.backend, self.binary)?;
        if let Some(model) = &self.model {
            write!(f, ", model: {model}")?;
        }
        f.write_str(")")
    }
}

/// Whether `fallback` can run while `primary` is paused on quota.
pub(crate) fn fallback_usable(
    primary: &QuotaTarget,
    fallback: &QuotaTarget,
    pause_end: impl Fn(&QuotaTarget) -> Option<DateTime<Utc>>,
) -> bool {
    fallback.can_replace(primary) && pause_end(fallback).is_none()
}

/// A quota or usage-limit error reported by an agent CLI.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct QuotaExhausted {
    /// When the quota resets, if the message said.
    pub(crate) reset_at: Option<DateTime<Utc>>,
    /// The message that reported it (trimmed, possibly joined from two lines).
    pub(crate) message: String,
    /// The model family a per-model limit applies to (lowercase, one of
    /// [`MODEL_FAMILIES`]). `None` for a general limit.
    pub(crate) model: Option<String>,
    /// The CLI's name for the limit (`seven_day_opus`), if this came from a
    /// structured limit record. `None` if it was read from
    /// message text (see [`QuotaTracker::merge`]).
    pub(crate) limit_type: Option<String>,
}

/// What a structured limit record says about one limit (see
/// `AgentBackend::quota_limit`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LimitReport {
    /// The limit refused a request.
    Exhausted(QuotaExhausted),
    /// The limit refused a request, but its type doesn't say which model it
    /// covers. Not a detection by itself: it supplies the exact reset time
    /// for a message that names the model.
    Unscoped {
        limit_type: String,
        reset_at: DateTime<Utc>,
    },
    /// A request was served under this limit type.
    Served(String),
}

impl QuotaExhausted {
    /// A limit from a structured record. A reset time in the past or
    /// implausibly far out is dropped.
    pub(crate) fn structured(
        limit_type: &str,
        model: Option<&str>,
        reset_epoch_secs: Option<i64>,
        message: String,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            reset_at: reset_epoch_secs.and_then(|epoch| plausible_reset(epoch, now)),
            message,
            model: model.map(str::to_string),
            limit_type: Some(limit_type.to_string()),
        }
    }

    /// The time to pause until: the reported reset time, or `now` plus the
    /// configured default pause when the message didn't give one.
    pub(crate) fn pause_until(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        self.reset_at.unwrap_or_else(|| now + default_pause())
    }
}

/// A structured record's reset time, unless it's in the past or implausibly
/// far out.
pub(crate) fn plausible_reset(epoch_secs: i64, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let reset_at = Utc.timestamp_opt(epoch_secs, 0).single()?;
    let ahead = reset_at.signed_duration_since(now).num_seconds();
    (ahead > 0 && ahead <= MAX_DATED_PAUSE_SECS).then_some(reset_at)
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
    let hit_word = hit_limit_word(&lower);
    let model = hit_word
        .and_then(limit_model)
        .or_else(|| weekly_limit_model(&lower));
    let window_hit = hit_word.is_some_and(is_limit_window);
    if !(QUOTA_PHRASES.iter().any(|p| lower.contains(p)) || window_hit || model.is_some())
        || NOT_EXHAUSTED_PHRASES.iter().any(|p| lower.contains(p))
        || reports_partial_usage(&lower)
    {
        return None;
    }
    Some(QuotaExhausted {
        reset_at: parse_reset_time(text, now),
        message: text.trim().to_string(),
        model: model.map(str::to_string),
        limit_type: None,
    })
}

/// The word naming the limit in "You've hit your <word> limit", if it is a
/// usage window or model family. Requires "have hit", so "about to hit your
/// weekly limit" and "haven't hit your weekly limit" don't count.
fn hit_limit_word(lower: &str) -> Option<&str> {
    const HIT: &str = " hit your ";
    lower.match_indices(HIT).find_map(|(i, _)| {
        let before = &lower[..i];
        if !["'ve", "’ve", "have"].iter().any(|h| before.ends_with(h)) {
            return None;
        }
        let (word, rest) = lower[i + HIT.len()..].split_once(' ')?;
        let is_word_end = |r: &str| !r.starts_with(|c: char| c.is_alphanumeric());
        (rest.strip_prefix("limit").is_some_and(is_word_end)
            && (is_limit_window(word) || limit_model(word).is_some()))
        .then_some(word)
    })
}

/// The model family in "<family> weekly limit reached", the model-first
/// wording of a per-model limit.
fn weekly_limit_model(lower: &str) -> Option<&'static str> {
    lower
        .match_indices(" weekly limit reached")
        .find_map(|(i, _)| {
            let word = lower[..i].rsplit(|c: char| !c.is_alphanumeric()).next()?;
            limit_model(word)
        })
}

/// The model family `word` names, if any.
fn limit_model(word: &str) -> Option<&'static str> {
    MODEL_FAMILIES.iter().find(|m| **m == word).copied()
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
    /// Type and reset time of the last [`LimitReport::Unscoped`], for the
    /// per-model message that follows it.
    unscoped: Option<(String, DateTime<Utc>)>,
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

    /// Records a detection and moves `hit_at` to now.
    ///
    /// Prefers a detection that carries a reset time. Claude Code reports a
    /// limit as a structured record and then as text: the record's reset
    /// time and model are kept, with the text as the message. Text that
    /// names a different model is about another limit, so it replaces the
    /// record. Text that names a model after an unscoped record takes that
    /// record's reset time.
    pub(crate) fn merge(&mut self, mut hit: QuotaExhausted) {
        self.hit_at = Some(std::time::Instant::now());
        if hit.limit_type.is_some() {
            self.unscoped = None;
        } else if hit.model.is_some() {
            if let Some((limit_type, reset_at)) = &self.unscoped {
                hit.limit_type = Some(limit_type.clone());
                hit.reset_at = Some(*reset_at);
            }
        }
        if let Some(existing) = &mut self.hit {
            if existing.limit_type.is_some() && hit.limit_type.is_none() {
                if hit.model.is_none() || hit.model == existing.model {
                    existing.reset_at = existing.reset_at.or(hit.reset_at);
                    existing.message = hit.message;
                    return;
                }
            } else if hit.limit_type.is_some() {
                if hit.model == existing.model {
                    hit.reset_at = hit.reset_at.or(existing.reset_at);
                }
            } else if existing.reset_at.is_some() && hit.reset_at.is_none() {
                return;
            }
        }
        self.hit = Some(hit);
    }

    /// When a quota message was last seen, if there is a detection.
    pub(crate) fn hit_at(&self) -> Option<std::time::Instant> {
        self.hit.as_ref().and(self.hit_at)
    }

    /// Applies a structured limit record. A request served under a limit
    /// drops an earlier detection from that limit's record: the run got past
    /// it, so it doesn't explain a later failure.
    pub(crate) fn report(&mut self, report: LimitReport) {
        match report {
            LimitReport::Exhausted(hit) => self.merge(hit),
            LimitReport::Unscoped {
                limit_type,
                reset_at,
            } => self.unscoped = Some((limit_type, reset_at)),
            LimitReport::Served(limit_type) => {
                self.unscoped = self.unscoped.take().filter(|(t, _)| *t != limit_type);
                let hit_type = self.hit.as_ref().and_then(|h| h.limit_type.as_ref());
                if hit_type == Some(&limit_type) {
                    self.clear();
                }
            }
        }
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

/// A recorded pause for one backend, binary, and model.
///
/// Files written before pauses had a binary lack the `backend` and `binary`
/// fields, so they don't parse and are ignored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct QuotaPause {
    /// Backend `config_key()`.
    pub(crate) backend: String,
    /// The CLI binary as configured.
    pub(crate) binary: String,
    /// The paused model: a family ("opus"), or agents with one `model`
    /// setting ("setting:opusplan"). `None` pauses every model.
    #[serde(default)]
    pub(crate) model: Option<String>,
    /// When the pause ends.
    pub(crate) until: DateTime<Utc>,
    /// The quota message that caused it.
    #[serde(default)]
    pub(crate) message: String,
    /// For a pause on a `model` setting: the families whose limits caused it.
    /// While it's active, extending one of theirs extends it too (see
    /// [`record_limit_in`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) limited_by: Vec<String>,
}

impl QuotaPause {
    /// What the pause applies to, e.g. `claude (binary: claude, model: opus)`.
    pub(crate) fn scope(&self) -> String {
        let model = match self.model.as_deref() {
            None => "all models".to_string(),
            Some(model) => match model.strip_prefix(SETTING_PREFIX) {
                Some(DEFAULT_MODEL) => "agents with no model set".to_string(),
                Some(setting) => format!("agents set to model {setting}"),
                None => format!("model: {model}"),
            },
        };
        format!("{} (binary: {}, {})", self.backend, self.binary, model)
    }

    /// File name without extension: readable backend and model, plus a hash
    /// that tells apart binaries and models that sanitize to the same text.
    fn file_stem(&self) -> String {
        let model = self.model.as_deref().unwrap_or("all");
        let readable: String = sanitize_key(model).chars().take(40).collect();
        let hash = fnv1a(
            [
                self.backend.as_str(),
                self.binary.as_str(),
                self.model.as_deref().unwrap_or(""),
            ]
            .join("\0")
            .as_bytes(),
        );
        format!("{}-{}-{:016x}", sanitize_key(&self.backend), readable, hash)
    }

    fn same_scope(&self, other: &QuotaPause) -> bool {
        self.backend == other.backend && self.binary == other.binary && self.model == other.model
    }
}

/// 64-bit FNV-1a. Unlike the standard library's hasher, its output is the
/// same in every build, so different Gru versions agree on file names.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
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

/// The pauses to record when `target`'s run stops on a limit for
/// `limit_model` (see [`QuotaTarget::models_to_pause`]).
fn pauses_for(
    target: &QuotaTarget,
    limit_model: Option<&str>,
    until: DateTime<Utc>,
    message: &str,
) -> Vec<QuotaPause> {
    target
        .models_to_pause(limit_model)
        .into_iter()
        .map(|model| QuotaPause {
            backend: target.backend.clone(),
            binary: target.binary.clone(),
            limited_by: match (&model, limit_model) {
                (Some(m), Some(family)) if m != family => vec![family.to_string()],
                _ => Vec::new(),
            },
            model,
            until,
            message: message.to_string(),
        })
        .collect()
}

/// Records a general limit (every model) on `target` until `until`.
#[cfg(test)]
pub(crate) fn record_pause(target: &QuotaTarget, until: DateTime<Utc>, message: &str) {
    record_pauses_logged(
        &quota_dir().unwrap(),
        &pauses_for(target, None, until, message),
    );
}

/// Records that `target`'s run stopped on `hit`, pausing what the limit
/// covers until `until`.
///
/// Doesn't shorten an existing pause: if another process already recorded a
/// later reset time, that one is kept. The read, compare and write happen
/// under a lock file per pause, so concurrent recorders can't overwrite a
/// later reset with an earlier one. Readers don't lock: the write is an
/// atomic rename. Errors are logged and swallowed, as the pause is a
/// coordination signal only.
///
/// The lock may retry with `thread::sleep` for tens of seconds under
/// contention, so the update runs on Tokio's blocking pool instead of
/// stalling a runtime worker. The directory is resolved first, on the
/// calling thread.
pub(crate) async fn record_quota_async(
    target: &QuotaTarget,
    hit: &QuotaExhausted,
    until: DateTime<Utc>,
) {
    let Some(dir) = quota_dir() else {
        log::debug!("Cannot resolve agent quota dir; not recording pause");
        return;
    };
    let pauses = pauses_for(target, hit.model.as_deref(), until, &hit.message);
    for pause in &pauses {
        log::warn!(
            "⏸️  Pausing {} until {}",
            pause.scope(),
            format_until(until)
        );
    }
    if let Err(e) = tokio::task::spawn_blocking(move || record_pauses_logged(&dir, &pauses)).await {
        log::warn!("Failed to record quota pause for {}: {}", target, e);
    }
}

fn record_pauses_logged(dir: &Path, pauses: &[QuotaPause]) {
    if let Err(e) = record_limit_in(dir, pauses, Utc::now()) {
        let scopes: Vec<String> = pauses.iter().map(QuotaPause::scope).collect();
        log::warn!(
            "Failed to record quota pause for {}: {:#}",
            scopes.join(", "),
            e
        );
    }
}

/// Records the pauses for one limit, then brings every active pause on a
/// `model` setting that depends on the same family up to the family's end.
///
/// The second step reads the files after writing, so of two processes
/// recording at once (one extending the family, one adding a setting), the
/// later one sees the other's file and the setting still gets the later end.
fn record_limit_in(dir: &Path, pauses: &[QuotaPause], now: DateTime<Utc>) -> std::io::Result<()> {
    for pause in pauses {
        record_pause_in(dir, pause, now)?;
    }
    let active = list_pauses_in(dir, now);
    for recorded in pauses {
        let Some(family) = active.iter().find(|p| p.same_scope(recorded)) else {
            continue;
        };
        let Some(family_name) = &family.model else {
            continue;
        };
        for dependent in active.iter().filter(|p| {
            p.backend == family.backend
                && p.binary == family.binary
                && p.limited_by.contains(family_name)
                && p.until < family.until
        }) {
            let extended = QuotaPause {
                until: family.until,
                message: family.message.clone(),
                ..dependent.clone()
            };
            record_pause_in(dir, &extended, now)?;
        }
    }
    Ok(())
}

/// Writes one pause, merged with an active one already on file: the later
/// end wins, and both sets of `limited_by` are kept.
fn record_pause_in(dir: &Path, pause: &QuotaPause, now: DateTime<Utc>) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let stem = pause.file_stem();
    // Held until this function returns (dropping the file releases it).
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{stem}.lock")))?;
    crate::file_lock::lock_with_timeout(&lock)?;
    let path = dir.join(format!("{stem}.json"));
    let mut merged = pause.clone();
    if let Some(existing) = read_pause_file(&path, now).filter(|p| p.same_scope(pause)) {
        for family in &existing.limited_by {
            if !merged.limited_by.contains(family) {
                merged.limited_by.push(family.clone());
            }
        }
        if existing.until >= pause.until {
            if merged.limited_by.len() == existing.limited_by.len() {
                return Ok(());
            }
            merged.until = existing.until;
            merged.message = existing.message;
        }
    }
    let json = serde_json::to_string(&merged)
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

/// Returns the active pause that applies to `target`, if any: the one that
/// ends last among the pauses on its account and on its model.
///
/// Expired or unreadable pause files are ignored but never deleted: a reader
/// can't tell whether another process just replaced the file with a fresh
/// pause, so deleting could erase it. There's one file per backend, binary
/// and model, and the next recorded pause overwrites it.
pub(crate) fn paused_until(target: &QuotaTarget) -> Option<QuotaPause> {
    read_pause_in(&quota_dir()?, target, Utc::now())
}

/// [`paused_until`] for the agent `backend` runs.
pub(crate) fn backend_paused_until(backend: &dyn crate::agent::AgentBackend) -> Option<QuotaPause> {
    paused_until(&QuotaTarget::of(backend))
}

/// When `target`'s active pause ends, if it is paused.
pub(crate) fn pause_end(target: &QuotaTarget) -> Option<DateTime<Utc>> {
    paused_until(target).map(|p| p.until)
}

fn read_pause_in(dir: &Path, target: &QuotaTarget, now: DateTime<Utc>) -> Option<QuotaPause> {
    target
        .pause_models()
        .into_iter()
        .filter_map(|model| {
            let wanted = QuotaPause {
                backend: target.backend.clone(),
                binary: target.binary.clone(),
                model,
                until: now,
                message: String::new(),
                limited_by: Vec::new(),
            };
            read_pause_file(&dir.join(format!("{}.json", wanted.file_stem())), now)
                .filter(|pause| pause.same_scope(&wanted))
        })
        .max_by_key(|pause| pause.until)
}

/// Reads one pause file. `None` if it's missing, unreadable, or expired.
fn read_pause_file(path: &Path, now: DateTime<Utc>) -> Option<QuotaPause> {
    let contents = fs::read_to_string(path).ok()?;
    serde_json::from_str::<QuotaPause>(&contents)
        .ok()
        .filter(|pause| pause.until > now)
}

/// Lists every active pause, sorted by backend, binary and model.
pub(crate) fn list_pauses() -> Vec<QuotaPause> {
    quota_dir()
        .map(|dir| list_pauses_in(&dir, Utc::now()))
        .unwrap_or_default()
}

fn list_pauses_in(dir: &Path, now: DateTime<Utc>) -> Vec<QuotaPause> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut pauses: Vec<QuotaPause> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| read_pause_file(&path, now))
        .collect();
    pauses
        .sort_by(|a, b| (&a.backend, &a.binary, &a.model).cmp(&(&b.backend, &b.binary, &b.model)));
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
/// used before per-Minion backends existed) unless `backend` is itself
/// Claude: moving to another Claude account or model is the user's choice to
/// make. Returns `None` when `backend`
/// isn't paused, when the fallback is paused too or may share the same limit
/// (see [`fallback_usable`]), when it could replace the session a Minion on
/// the same backend resumes (Codex's `resume --last`), when it can't be resolved, or when its executable
/// isn't installed (e.g. `quota_fallback` unset and only Pi or agy present)
/// — callers then use the Minion's own backend, so these runs defer for the
/// reset instead of failing to spawn.
pub(crate) fn aux_fallback_backend(
    backend: &dyn crate::agent::AgentBackend,
) -> Option<Box<dyn crate::agent::AgentBackend>> {
    let config = crate::config::try_load_agent_config_lenient();
    let configured = config.as_ref().and_then(|c| c.agent.quota_fallback.clone());
    let name = aux_fallback_name(backend.config_key(), configured)?;
    aux_fallback_with(
        backend,
        &name,
        |n| crate::agent_registry::resolve_agent_with_config(n, config.as_ref()),
        pause_end,
        backend_executable_available,
    )
}

/// The fallback agent for auxiliary runs on `backend_key`: the configured
/// one, else `claude` for other backends.
fn aux_fallback_name(backend_key: &str, configured: Option<String>) -> Option<String> {
    let default = crate::agent_registry::DEFAULT_AGENT;
    configured.or_else(|| (backend_key != default).then(|| default.to_string()))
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
    pause_end: impl Fn(&QuotaTarget) -> Option<DateTime<Utc>>,
    is_available: impl Fn(&dyn crate::agent::AgentBackend) -> bool,
) -> Option<Box<dyn crate::agent::AgentBackend>> {
    let primary = QuotaTarget::of(backend);
    let until = pause_end(&primary)?;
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
    if !fallback_usable(&primary, &QuotaTarget::of(&*resolved.backend), pause_end) {
        return None;
    }
    // The run would start a session in the Minion's checkout, and binaries
    // may share session storage, so the Minion's next "resume latest" could
    // continue this run's conversation instead of its own.
    if backend.resumes_latest_session() && resolved.backend.config_key() == backend.config_key() {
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
            "You've hit your opusculum limit",
            "You're about to hit your Opus limit · resets 3pm",
        ] {
            assert!(detect_quota_text_at(msg, now).is_none(), "{msg}");
        }
    }

    #[test]
    fn claude_per_model_limits() {
        // 2026-06-15, 10:00.
        let now = at(10, 0);
        for (msg, model) in [
            (
                "You've hit your Opus limit · resets Jun 18 at 7:28am (America/New_York)",
                "opus",
            ),
            (
                "You've hit your Sonnet limit · resets Jun 18 at 7:28am (America/New_York)",
                "sonnet",
            ),
            (
                "You've hit your Fable limit · resets Jun 18 at 7:28am (America/New_York). \
                 Switch to another model to continue.",
                "fable",
            ),
        ] {
            let hit = detect_quota_text_at(msg, now).unwrap_or_else(|| panic!("{msg}"));
            assert_eq!(hit.model.as_deref(), Some(model));
            let local = hit.reset_at.unwrap().with_timezone(&Local);
            assert_eq!(local.format("%m-%d %H:%M").to_string(), "06-18 07:28");
        }
        // Model-first wording.
        let msg = "Opus weekly limit reached ∙ resets 3pm";
        let hit = detect_quota_text_at(msg, now).unwrap();
        assert_eq!(hit.model.as_deref(), Some("opus"));
        assert_eq!(secs_until(&hit, now), 5 * 3600);

        for msg in [
            "You've hit your weekly limit",
            "Weekly limit reached ∙ resets 3pm",
            "Claude weekly limit reached",
        ] {
            let general = detect_quota_text_at(msg, now).unwrap();
            assert_eq!(general.model, None, "{msg}");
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
    fn tracker_prefers_structured_limits() {
        let now = at(10, 0);
        let utc = now.with_timezone(&Utc);
        let epoch = utc.timestamp() + 86_400;
        let track = |model, text: &str| {
            let mut tracker = QuotaTracker::default();
            tracker.merge(QuotaExhausted::structured(
                "limit",
                model,
                Some(epoch),
                "event".into(),
                utc,
            ));
            tracker.observe_at(text, now);
            tracker.into_hit().unwrap()
        };
        // Same limit: the record's reset time, the text's message.
        let hit = track(Some("opus"), "You've hit your Opus limit · resets in 5m");
        assert_eq!(hit.reset_at.unwrap().timestamp(), epoch);
        assert_eq!(hit.message, "You've hit your Opus limit · resets in 5m");
        // Text without a model doesn't widen a per-model limit.
        let hit = track(Some("opus"), "You've hit your limit");
        assert_eq!(hit.model.as_deref(), Some("opus"));
        // Text naming another model is a different limit.
        let hit = track(None, "You've hit your Fable limit · resets in 5m");
        assert_eq!(hit.model.as_deref(), Some("fable"));
        assert_eq!(secs_until(&hit, now), 300);
    }

    #[test]
    fn a_request_served_under_a_limit_clears_its_rejection() {
        let rejected = || {
            let mut tracker = QuotaTracker::default();
            let hit =
                QuotaExhausted::structured("seven_day", None, None, "event".into(), Utc::now());
            tracker.report(LimitReport::Exhausted(hit));
            tracker.observe("You've hit your weekly limit");
            tracker
        };
        let mut tracker = rejected();
        tracker.report(LimitReport::Served("seven_day".into()));
        assert!(tracker.hit_at().is_none());
        assert!(tracker.into_hit().is_none());
        // Another limit's status says nothing about this one.
        let mut tracker = rejected();
        tracker.report(LimitReport::Served("five_hour".into()));
        assert!(tracker.into_hit().is_some());
    }

    #[test]
    fn unscoped_records_supply_the_reset_time_for_a_named_model() {
        let now = at(10, 0);
        let reset_at = now.with_timezone(&Utc) + ChronoDuration::seconds(86_401);
        let tracker = || {
            let mut tracker = QuotaTracker::default();
            tracker.report(LimitReport::Unscoped {
                limit_type: "extra".into(),
                reset_at,
            });
            tracker
        };
        // Not a detection by itself.
        assert!(tracker().into_hit().is_none());

        let fable = "You've hit your Fable limit · resets in 5m";
        let mut t = tracker();
        t.observe_at(fable, now);
        t.observe_at(fable, now);
        let hit = t.into_hit().unwrap();
        assert_eq!(hit.model.as_deref(), Some("fable"));
        assert_eq!(hit.reset_at, Some(reset_at));
        assert_eq!(hit.message, fable);

        // A message about a general limit keeps its own time.
        let mut t = tracker();
        t.observe_at("You've hit your weekly limit · resets in 5m", now);
        assert_eq!(secs_until(&t.into_hit().unwrap(), now), 300);

        // A request served under the limit drops the record.
        let mut t = tracker();
        t.report(LimitReport::Served("extra".into()));
        t.observe_at(fable, now);
        assert_eq!(secs_until(&t.into_hit().unwrap(), now), 300);
    }

    #[test]
    fn structured_limit_drops_implausible_reset_times() {
        let now = Utc::now();
        for epoch in [
            0,
            now.timestamp() - 5,
            now.timestamp() + 40 * 86_400,
            i64::MAX,
        ] {
            let hit = QuotaExhausted::structured("limit", None, Some(epoch), "x".into(), now);
            assert_eq!(hit.reset_at, None, "{epoch}");
        }
    }

    #[test]
    fn tracker_without_quota_lines_has_no_hit() {
        let mut tracker = QuotaTracker::default();
        tracker.observe("Resets in 4h");
        tracker.observe("all good");
        assert!(tracker.into_hit().is_none());
    }

    fn target(binary: &str, model: Option<&str>) -> QuotaTarget {
        QuotaTarget {
            backend: "claude".to_string(),
            binary: binary.to_string(),
            model: model.map(str::to_string),
        }
    }

    /// Records a limit that `target`'s run hit.
    fn record(
        dir: &Path,
        target: &QuotaTarget,
        limit_model: Option<&str>,
        until: DateTime<Utc>,
        message: &str,
        now: DateTime<Utc>,
    ) {
        record_limit_in(dir, &pauses_for(target, limit_model, until, message), now).unwrap();
    }

    #[test]
    fn per_model_pause_spares_other_models_and_binaries() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let until = now + ChronoDuration::hours(2);
        let opus = target("claude", Some("claude-opus-5-5"));
        record(tmp.path(), &opus, Some("opus"), until, "Opus limit", now);

        let paused = |t: &QuotaTarget| read_pause_in(tmp.path(), t, now).is_some();
        for model in ["claude-opus-5-5", "opus", "Opus", "opus[1m]"] {
            assert!(paused(&target("claude", Some(model))), "{model}");
        }
        for model in ["sonnet", "claude-sonnet-5-5", "haiku"] {
            assert!(!paused(&target("claude", Some(model))), "{model}");
        }
        assert!(!paused(&target("claude", None)));
        assert!(!paused(&target("/opt/claude-work", Some("opus"))));
        let mut other_backend = target("claude", Some("opus"));
        other_backend.backend = "barehand".to_string();
        assert!(!paused(&other_backend));
        assert_eq!(list_pauses_in(tmp.path(), now).len(), 1);
    }

    #[test]
    fn general_pause_covers_every_model_on_the_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let until = now + ChronoDuration::hours(2);
        let opus = target("claude", Some("opus"));
        record(tmp.path(), &opus, None, until, "5-hour limit", now);
        for model in [None, Some("opus"), Some("sonnet"), Some("opusplan")] {
            let pause = read_pause_in(tmp.path(), &target("claude", model), now).unwrap();
            assert_eq!(pause.until, until);
            assert_eq!(pause.message, "5-hour limit");
            assert!(read_pause_in(tmp.path(), &target("claude-work", model), now).is_none());
        }
    }

    #[test]
    fn per_model_limit_also_pauses_an_agent_of_unknown_model() {
        for model in [None, Some("opusplan")] {
            let tmp = tempfile::tempdir().unwrap();
            let now = Utc::now();
            let until = now + ChronoDuration::hours(2);
            let own = target("claude", model);
            record(tmp.path(), &own, Some("opus"), until, "Opus limit", now);
            let paused = |t: &QuotaTarget| read_pause_in(tmp.path(), t, now).is_some();
            assert!(paused(&own), "{model:?} would restart before the reset");
            assert!(paused(&target("claude", Some("opus"))));
            assert!(!paused(&target("claude", Some("sonnet"))));
        }
    }

    #[test]
    fn extending_a_family_extends_settings_that_depend_on_it() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let hours = |n| now + ChronoDuration::hours(n);
        let end = |t: &QuotaTarget, at| read_pause_in(tmp.path(), t, at).map(|p| p.until);
        let (unset, opus) = (target("claude", None), target("claude", Some("opus")));
        let plan = target("claude", Some("opusplan"));

        record(tmp.path(), &unset, Some("opus"), hours(2), "first", now);
        record(tmp.path(), &opus, Some("opus"), hours(5), "later", now);
        assert_eq!(end(&unset, now), Some(hours(5)));
        // An agent that hits the limit with an older reset time waits too.
        record(tmp.path(), &plan, Some("opus"), hours(1), "stale", now);
        assert_eq!(end(&plan, now), Some(hours(5)));

        // A second family is tracked as well as the first.
        record(tmp.path(), &plan, Some("sonnet"), hours(3), "sonnet", now);
        record(tmp.path(), &opus, Some("opus"), hours(6), "opus", now);
        assert_eq!(end(&plan, now), Some(hours(6)));
        let sonnet = target("claude", Some("sonnet"));
        assert_eq!(end(&sonnet, now), Some(hours(3)));
        record(tmp.path(), &sonnet, Some("sonnet"), hours(8), "sonnet", now);
        assert_eq!(end(&plan, now), Some(hours(8)));
        assert_eq!(end(&unset, now), Some(hours(6)));

        // Once over, a setting's pause isn't revived by a new limit.
        record(tmp.path(), &opus, Some("opus"), hours(20), "new", hours(9));
        assert_eq!(end(&unset, hours(9)), None);
    }

    #[test]
    fn a_run_stopped_by_another_models_limit_pauses_only_its_own_setting() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let until = now + ChronoDuration::hours(2);
        let own = target("claude", Some("sonnet"));
        record(tmp.path(), &own, Some("opus"), until, "Opus limit", now);
        let paused = |t: &QuotaTarget| read_pause_in(tmp.path(), t, now).is_some();
        assert!(paused(&own));
        assert!(!paused(&target("claude", Some("claude-sonnet-5-5"))));
    }

    #[test]
    fn the_longest_applicable_pause_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let opus = target("claude", Some("opus"));
        let (short, long) = (
            now + ChronoDuration::hours(1),
            now + ChronoDuration::days(3),
        );
        record(tmp.path(), &opus, None, short, "5-hour", now);
        record(tmp.path(), &opus, Some("opus"), long, "Opus", now);
        let end = |model| {
            read_pause_in(tmp.path(), &target("claude", Some(model)), now)
                .unwrap()
                .until
        };
        assert_eq!(end("opus"), long);
        assert_eq!(end("sonnet"), short);
    }

    #[test]
    fn pause_files_from_older_versions_are_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let until = now + ChronoDuration::hours(2);
        let old = format!(r#"{{"until":"{}","message":"old"}}"#, until.to_rfc3339());
        fs::write(tmp.path().join("claude.json"), old).unwrap();
        assert!(read_pause_in(tmp.path(), &target("claude", None), now).is_none());
        assert!(list_pauses_in(tmp.path(), now).is_empty());
        // Recording next to it still works.
        record(tmp.path(), &target("claude", None), None, until, "new", now);
        assert_eq!(list_pauses_in(tmp.path(), now).len(), 1);
    }

    #[test]
    fn pause_scope_names_binary_and_model() {
        let scope = |limit| {
            pauses_for(&target("claude-work", None), limit, Utc::now(), "m")
                .iter()
                .map(QuotaPause::scope)
                .collect::<Vec<_>>()
        };
        assert_eq!(scope(None), ["claude (binary: claude-work, all models)"]);
        assert_eq!(
            scope(Some("opus")),
            [
                "claude (binary: claude-work, model: opus)",
                "claude (binary: claude-work, agents with no model set)",
            ]
        );
    }

    #[test]
    fn concurrent_recorders_keep_the_latest_reset() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let handles: Vec<_> = (1..=16)
            .map(|i| {
                let dir = tmp.path().to_path_buf();
                std::thread::spawn(move || {
                    let until = now + ChronoDuration::minutes(i);
                    record(&dir, &target("claude", None), None, until, "q", now);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let pause = read_pause_in(tmp.path(), &target("claude", None), now).unwrap();
        assert_eq!(pause.until, now + ChronoDuration::minutes(16));
        // Only the pause file is listed, not the lock file.
        assert_eq!(list_pauses_in(tmp.path(), now).len(), 1);
    }

    #[test]
    fn record_pause_never_shortens_existing_pause() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let claude = target("claude", None);
        let later = now + ChronoDuration::hours(4);
        let sooner = now + ChronoDuration::hours(1);
        record(tmp.path(), &claude, None, later, "first", now);
        record(tmp.path(), &claude, None, sooner, "x", now);
        let pause = read_pause_in(tmp.path(), &claude, now).unwrap();
        assert_eq!(pause.until, later);
        assert_eq!(pause.message, "first");

        let even_later = now + ChronoDuration::hours(6);
        record(tmp.path(), &claude, None, even_later, "second", now);
        let pause = read_pause_in(tmp.path(), &claude, now).unwrap();
        assert_eq!(pause.until, even_later);
    }

    #[test]
    fn expired_pause_is_ignored_but_kept_on_read() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let claude = target("claude", None);
        let soon = now + ChronoDuration::minutes(5);
        record(tmp.path(), &claude, None, soon, "q", now);
        let later = now + ChronoDuration::minutes(10);
        assert!(read_pause_in(tmp.path(), &claude, later).is_none());
        assert!(list_pauses_in(tmp.path(), later).is_empty());
        // Not deleted: a reader could otherwise erase a fresh pause another
        // process wrote in between.
        let json_files = fs::read_dir(tmp.path())
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().extension() == Some("json".as_ref()))
            .count();
        assert_eq!(json_files, 1);
        // A new pause replaces the expired file.
        let next = later + ChronoDuration::minutes(5);
        record(tmp.path(), &claude, None, next, "q2", later);
        let pause = read_pause_in(tmp.path(), &claude, later).unwrap();
        assert_eq!(pause.message, "q2");
    }

    #[test]
    fn list_pauses_returns_active_sorted() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let until = now + ChronoDuration::hours(1);
        let work = target("work", Some("opus"));
        record(tmp.path(), &work, Some("opus"), until, "b", now);
        record(tmp.path(), &work, None, until, "b", now);
        record(tmp.path(), &target("claude", None), None, until, "a", now);
        fs::write(tmp.path().join("garbage.json"), "not json").unwrap();
        let listed: Vec<_> = list_pauses_in(tmp.path(), now)
            .into_iter()
            .map(|p| (p.binary, p.model))
            .collect();
        assert_eq!(
            listed,
            vec![
                ("claude".to_string(), None),
                ("work".to_string(), None),
                ("work".to_string(), Some("opus".to_string())),
            ]
        );
    }

    #[test]
    fn fallback_on_the_same_backend_needs_another_model_or_binary() {
        let until = Utc::now() + ChronoDuration::hours(1);
        let opus_paused = |t: &QuotaTarget| {
            (t.binary == "claude" && t.model.as_deref() == Some("opus")).then_some(until)
        };
        let opus = target("claude", Some("opus"));
        let usable = |fallback: &QuotaTarget| fallback_usable(&opus, fallback, opus_paused);
        assert!(usable(&target("claude", Some("sonnet"))));
        assert!(usable(&target("claude-work", Some("opus"))));
        assert!(usable(&target("claude-work", None)));
        assert!(!usable(&opus));
        // Its default model may be the one that ran out.
        assert!(!usable(&target("claude", None)));
    }

    fn resolve_builtin(name: &str) -> anyhow::Result<crate::agent_registry::ResolvedAgent> {
        crate::agent_registry::resolve_agent_with_config(name, None)
    }

    #[test]
    fn aux_fallback_changes_claude_accounts_only_when_configured() {
        assert_eq!(aux_fallback_name("codex", None).as_deref(), Some("claude"));
        assert_eq!(aux_fallback_name("claude", None), None);
        let other = aux_fallback_name("claude", Some("work".to_string()));
        assert_eq!(other.as_deref(), Some("work"));
    }

    #[test]
    fn aux_fallback_only_when_backend_paused() {
        let agy = crate::antigravity_backend::AntigravityBackend::new(None, None, None);
        let later = Utc::now() + ChronoDuration::hours(1);

        // Not paused: keep the Minion's own backend.
        assert!(aux_fallback_with(&agy, "claude", resolve_builtin, |_| None, |_| true).is_none());

        // Paused: switch to the fallback.
        let paused_agy = |t: &QuotaTarget| (t.backend == "antigravity").then_some(later);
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
    fn aux_fallback_never_shares_a_latest_session_backend() {
        let later = Utc::now() + ChronoDuration::hours(1);
        let config: crate::config::LabConfig =
            toml::from_str("[agent.profiles.work]\nbackend = \"codex\"\nbinary = \"codex-work\"\n")
                .unwrap();
        let resolve = |n: &str| crate::agent_registry::resolve_agent_with_config(n, Some(&config));
        let paused = |t: &QuotaTarget| (t.binary != "codex-work").then_some(later);
        // `codex exec resume --last` could pick up the fallback's session.
        let codex = resolve("codex").unwrap().backend;
        assert!(aux_fallback_with(&*codex, "work", resolve, paused, |_| true).is_none());
        // Another backend's sessions are separate.
        let agy = resolve("antigravity").unwrap().backend;
        assert!(aux_fallback_with(&*agy, "work", resolve, paused, |_| true).is_some());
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
        let agy = crate::agent_registry::quota_target("antigravity", None);
        assert_eq!(agy.binary, "agy");
        assert!(paused_until(&agy).is_none());
        record_pause(&agy, Utc::now() + ChronoDuration::hours(1), "quota");
        assert!(paused_until(&agy).is_some());
        assert_eq!(list_pauses().len(), 1);
    }
}
