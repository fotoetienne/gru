//! Decides when an agent that has stopped printing is stuck.
//!
//! Silence alone doesn't mean an agent is stuck: agent CLIs print nothing
//! during a long build or a long reasoning turn. The watchdog combines how long
//! the agent has been silent, what it was doing when it went silent, and
//! whether its process tree is still using CPU or disk.

use crate::agent::AgentEvent;
use crate::agent_runner::AgentRunnerError;
use crate::process_activity::{sample_tree, TreeSample};
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// Idle limit at startup, between turns, and while a tool runs: no output and
/// no process-tree activity for this long means the agent is stuck.
pub(crate) const STREAM_TIMEOUT_SECS: u64 = 300;

/// Idle limit while waiting on the model. Longer, because the local process
/// tree is expected to be idle during a reasoning turn or an API retry backoff.
pub(crate) const MODEL_IDLE_TIMEOUT_SECS: u64 = 600;

/// Time without an event before warning the user.
pub(crate) const INACTIVITY_WARNING_SECS: u64 = 300;

/// Time without an event after which the agent is stopped even if its process
/// tree is busy.
pub(crate) const INACTIVITY_STUCK_SECS: u64 = 1200;

/// How often to sample the process tree while the agent is silent.
const POLL_INTERVAL_SECS: u64 = 30;

/// Watchdog time limits. Tests shorten them; everything else uses `default()`.
#[derive(Debug, Clone)]
pub(crate) struct SilenceLimits {
    pub(crate) poll: Duration,
    pub(crate) idle: Duration,
    pub(crate) model_idle: Duration,
    pub(crate) warning: Duration,
    pub(crate) hard_cap: Duration,
}

impl Default for SilenceLimits {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(POLL_INTERVAL_SECS),
            idle: Duration::from_secs(STREAM_TIMEOUT_SECS),
            model_idle: Duration::from_secs(MODEL_IDLE_TIMEOUT_SECS),
            warning: Duration::from_secs(INACTIVITY_WARNING_SECS),
            hard_cap: Duration::from_secs(INACTIVITY_STUCK_SECS),
        }
    }
}

/// What the agent was last seen doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Startup,
    WaitingOnModel,
    RunningTool,
    BetweenTurns,
}

impl std::fmt::Display for Phase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Phase::Startup => "starting up",
            Phase::WaitingOnModel => "waiting on the model",
            Phase::RunningTool => "running a tool",
            Phase::BetweenTurns => "between turns",
        })
    }
}

/// Tracks one agent run's output, phase, and process-tree activity.
pub(crate) struct SilenceWatchdog {
    limits: SilenceLimits,
    /// Last time the agent wrote anything, including blank lines.
    last_output: Instant,
    /// Last time the agent wrote a non-blank line.
    last_event: Instant,
    /// Last time the process tree was seen working during this silence.
    last_tree_activity: Option<Instant>,
    /// Previous process-tree sample from this silence.
    sample: Option<TreeSample>,
    /// Phase when no tool is running.
    base_phase: Phase,
    /// Tool calls whose result hasn't arrived.
    running_tools: HashSet<String>,
    /// Whether a tool result has arrived that the model hasn't responded to.
    result_unanswered: bool,
    warned: bool,
}

impl SilenceWatchdog {
    pub(crate) fn new(limits: SilenceLimits, now: Instant) -> Self {
        Self {
            limits,
            last_output: now,
            last_event: now,
            last_tree_activity: None,
            sample: None,
            base_phase: Phase::Startup,
            running_tools: HashSet::new(),
            result_unanswered: false,
            warned: false,
        }
    }

    /// How long to wait for output before sampling the process tree.
    pub(crate) fn poll_interval(&self) -> Duration {
        self.limits.poll
    }

    /// Records that the agent wrote something, possibly a blank or partial
    /// line.
    pub(crate) fn on_output(&mut self, now: Instant) {
        self.last_output = now;
        // Activity is only compared within one silence.
        self.last_tree_activity = None;
        self.sample = None;
    }

    /// Records a non-blank line.
    pub(crate) fn on_line(&mut self, now: Instant) {
        self.last_event = now;
        self.warned = false;
        // Output means the CLI is up, so the model request comes next. Claude
        // has no event for this: its first one arrives with the response.
        if self.base_phase == Phase::Startup {
            self.base_phase = Phase::WaitingOnModel;
        }
    }

    /// Updates the phase from a parsed event.
    pub(crate) fn on_event(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::ToolUse { tool_use_id, .. } => {
                self.running_tools.insert(tool_use_id.clone());
            }
            AgentEvent::ToolResult { tool_use_id, .. } => {
                self.running_tools.remove(tool_use_id);
                self.result_unanswered = true;
                self.base_phase = Phase::WaitingOnModel;
            }
            AgentEvent::Started { .. } => {
                // A new message means earlier tool calls are over, even if a
                // result was never reported for one of them.
                self.running_tools.clear();
                self.result_unanswered = false;
                self.base_phase = Phase::WaitingOnModel;
            }
            AgentEvent::Thinking { .. } | AgentEvent::TextDelta { .. } => {
                self.result_unanswered = false;
                self.base_phase = Phase::WaitingOnModel;
            }
            AgentEvent::MessageComplete { .. } => {
                // Claude can finish a quick tool before the message that
                // called it is complete. The next model request follows.
                if !self.result_unanswered {
                    self.base_phase = Phase::BetweenTurns;
                }
            }
            AgentEvent::Finished { .. } => {
                self.running_tools.clear();
                self.base_phase = Phase::BetweenTurns;
            }
            AgentEvent::Error { .. } | AgentEvent::ModelInfo { .. } | AgentEvent::Ping => {}
        }
    }

    /// Samples the process tree and records whether it worked since the
    /// previous sample. A failed sample counts as no activity, which leaves
    /// the idle limit measured from the agent's last output.
    pub(crate) async fn sample_activity(&mut self, pid: Option<u32>) {
        let Some(pid) = pid else { return };
        let Some(sample) = sample_tree(pid).await else {
            return;
        };
        if let Some(previous) = &self.sample {
            if sample.is_active_since(previous) {
                self.last_tree_activity = Some(Instant::now());
            }
        }
        self.sample = Some(sample);
    }

    /// Returns an error if the agent is stuck, and warns once per silence that
    /// lasts past the warning threshold.
    pub(crate) fn check(&mut self, now: Instant) -> Result<(), AgentRunnerError> {
        let phase = self.phase();
        let since_event = now.saturating_duration_since(self.last_event);
        let since_output = now.saturating_duration_since(self.last_output);
        let idle_for = match self.last_tree_activity {
            Some(at) => since_output.min(now.saturating_duration_since(at)),
            None => since_output,
        };

        if since_event >= self.limits.hard_cap {
            log::error!(
                "❌ Task appears stuck (no activity for {} minutes while {})",
                since_event.as_secs() / 60,
                phase
            );
            return Err(AgentRunnerError::InactivityStuck {
                minutes: since_event.as_secs() / 60,
            });
        }
        if idle_for >= self.idle_limit(phase) {
            log::error!(
                "❌ Task appears stuck (no output for {}s and no process activity for {}s while {})",
                since_output.as_secs(),
                idle_for.as_secs(),
                phase
            );
            return Err(AgentRunnerError::StreamTimeout {
                seconds: since_output.as_secs(),
            });
        }
        if since_event >= self.limits.warning && !self.warned {
            log::warn!(
                "⚠️  No activity for {} minutes while {}{}",
                since_event.as_secs() / 60,
                phase,
                if self.last_tree_activity.is_some() {
                    "; its processes are still working"
                } else {
                    ""
                }
            );
            self.warned = true;
        }
        Ok(())
    }

    fn phase(&self) -> Phase {
        if self.running_tools.is_empty() {
            self.base_phase
        } else {
            Phase::RunningTool
        }
    }

    fn idle_limit(&self, phase: Phase) -> Duration {
        match phase {
            Phase::WaitingOnModel => self.limits.model_idle,
            Phase::Startup | Phase::RunningTool | Phase::BetweenTurns => self.limits.idle,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn tool_use(id: &str) -> AgentEvent {
        AgentEvent::ToolUse {
            tool_name: "Bash".to_string(),
            tool_use_id: id.to_string(),
            input_summary: None,
        }
    }

    fn tool_result(id: &str) -> AgentEvent {
        AgentEvent::ToolResult {
            tool_use_id: id.to_string(),
            content: String::new(),
            is_error: false,
        }
    }

    fn watchdog(events: &[AgentEvent]) -> (SilenceWatchdog, Instant) {
        let start = Instant::now();
        let mut dog = SilenceWatchdog::new(SilenceLimits::default(), start);
        for event in events {
            dog.on_event(event);
        }
        (dog, start)
    }

    #[test]
    fn test_phase_follows_events() {
        let (mut dog, _) = watchdog(&[]);
        assert_eq!(dog.phase(), Phase::Startup);

        // Claude reports the message as complete before the tool runs.
        let complete = AgentEvent::MessageComplete {
            stop_reason: None,
            usage: None,
        };
        let steps = [
            (AgentEvent::Started { usage: None }, Phase::WaitingOnModel),
            (tool_use("a"), Phase::RunningTool),
            (tool_use("b"), Phase::RunningTool),
            (complete.clone(), Phase::RunningTool),
            (AgentEvent::Ping, Phase::RunningTool),
            (tool_result("a"), Phase::RunningTool),
            (tool_result("b"), Phase::WaitingOnModel),
            // A fast tool can finish before its message does.
            (complete.clone(), Phase::WaitingOnModel),
            (AgentEvent::Started { usage: None }, Phase::WaitingOnModel),
            (complete, Phase::BetweenTurns),
            (AgentEvent::Thinking { text: None }, Phase::WaitingOnModel),
            (tool_use("no result"), Phase::RunningTool),
            (AgentEvent::Started { usage: None }, Phase::WaitingOnModel),
            (AgentEvent::Finished { usage: None }, Phase::BetweenTurns),
        ];
        for (event, expected) in steps {
            dog.on_event(&event);
            assert_eq!(dog.phase(), expected, "after {event:?}");
        }
    }

    #[test]
    fn test_first_line_ends_startup() {
        let (mut dog, start) = watchdog(&[]);
        dog.on_output(start);
        assert_eq!(dog.phase(), Phase::Startup, "blank lines don't count");
        dog.on_line(start);
        assert_eq!(dog.phase(), Phase::WaitingOnModel);
    }

    #[test]
    fn test_idle_tool_is_stopped_at_idle_limit() {
        let (mut dog, start) = watchdog(&[tool_use("a")]);
        assert!(dog.check(start + secs(STREAM_TIMEOUT_SECS - 1)).is_ok());
        assert!(matches!(
            dog.check(start + secs(STREAM_TIMEOUT_SECS)),
            Err(AgentRunnerError::StreamTimeout { seconds }) if seconds == STREAM_TIMEOUT_SECS
        ));
    }

    #[test]
    fn test_waiting_on_model_gets_longer_idle_limit() {
        let (mut dog, start) = watchdog(&[AgentEvent::Started { usage: None }]);
        assert!(dog.check(start + secs(MODEL_IDLE_TIMEOUT_SECS - 1)).is_ok());
        assert!(dog.check(start + secs(MODEL_IDLE_TIMEOUT_SECS)).is_err());
    }

    #[test]
    fn test_tree_activity_extends_idle_limit_until_hard_cap() {
        let (mut dog, start) = watchdog(&[tool_use("a")]);
        dog.last_tree_activity = Some(start + secs(500));
        assert!(dog.check(start + secs(799)).is_ok());
        // Reports the whole silence, not just the idle part.
        assert!(matches!(
            dog.check(start + secs(800)),
            Err(AgentRunnerError::StreamTimeout { seconds: 800 })
        ));

        dog.last_tree_activity = Some(start + secs(INACTIVITY_STUCK_SECS));
        assert!(dog.check(start + secs(INACTIVITY_STUCK_SECS - 1)).is_ok());
        assert!(matches!(
            dog.check(start + secs(INACTIVITY_STUCK_SECS)),
            Err(AgentRunnerError::InactivityStuck { minutes }) if minutes == INACTIVITY_STUCK_SECS / 60
        ));
    }

    #[test]
    fn test_output_resets_silence() {
        let (mut dog, start) = watchdog(&[tool_use("a")]);
        dog.last_tree_activity = Some(start);
        let later = start + secs(1000);
        dog.on_output(later);
        dog.on_line(later);
        assert!(dog.last_tree_activity.is_none());
        assert!(dog.check(later + secs(STREAM_TIMEOUT_SECS - 1)).is_ok());
        assert!(dog.check(later + secs(STREAM_TIMEOUT_SECS)).is_err());
    }

    #[test]
    fn test_blank_lines_do_not_extend_hard_cap() {
        let (mut dog, start) = watchdog(&[tool_use("a")]);
        let cap = start + secs(INACTIVITY_STUCK_SECS);
        dog.on_output(cap);
        assert!(matches!(
            dog.check(cap),
            Err(AgentRunnerError::InactivityStuck { .. })
        ));
    }

    #[test]
    fn test_warns_once_per_silence() {
        let (mut dog, start) = watchdog(&[AgentEvent::Started { usage: None }]);
        let warn_at = start + secs(INACTIVITY_WARNING_SECS);
        dog.check(warn_at - secs(1)).unwrap();
        assert!(!dog.warned);
        dog.check(warn_at).unwrap();
        assert!(dog.warned);
        dog.on_line(warn_at);
        assert!(!dog.warned);
    }
}
