//! Decides when an agent that has stopped printing is stuck.
//!
//! Silence alone doesn't mean an agent is stuck: agent CLIs print nothing
//! during a long build or a long reasoning turn. The watchdog combines how long
//! the agent has been silent, what it was doing when it went silent, and
//! whether its process tree is still using CPU or disk.

use crate::agent::AgentEvent;
use crate::agent_runner::AgentRunnerError;
use crate::process_activity::{ProcessTree, TreeSample};
use std::collections::HashMap;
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

/// Tools that run no local process of their own, so an idle process tree says
/// nothing about them. `Agent` and `Task` (its older name) are Claude
/// subagents, which spend their time on model requests. `todo_list` is Codex's
/// plan, an item that can stay open while the turn goes on.
const MODEL_BOUND_TOOLS: &[&str] = &["Agent", "Task", "todo_list"];

/// What the agent was last seen doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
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

/// What the process tree did during a silence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TreeActivity {
    /// The tree couldn't be sampled.
    Unknown,
    /// No activity was seen.
    Idle,
    /// Activity was last seen this many seconds ago.
    LastActive { seconds: u64 },
}

/// What the agent was doing when it went silent, for error messages and logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SilenceContext {
    pub(crate) phase: Phase,
    pub(crate) activity: TreeActivity,
}

impl std::fmt::Display for SilenceContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "while {} ", self.phase)?;
        match self.activity {
            TreeActivity::Unknown => f.write_str("(process activity unknown)"),
            TreeActivity::Idle => f.write_str("(its processes were idle)"),
            TreeActivity::LastActive { seconds } => {
                write!(f, "(its processes were last active {seconds} seconds ago)")
            }
        }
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
    /// The agent's processes, followed for the whole run so that one whose
    /// parent exits stays in view.
    tree: ProcessTree,
    /// Previous process-tree sample from this silence.
    sample: Option<TreeSample>,
    /// Whether the latest sample could be compared with an earlier one.
    activity_known: bool,
    /// Phase when no tool is running.
    base_phase: Phase,
    /// Tool calls whose result hasn't arrived, by ID. The value is whether the
    /// tool is one of `MODEL_BOUND_TOOLS`.
    running_tools: HashMap<String, bool>,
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
            tree: ProcessTree::default(),
            sample: None,
            activity_known: false,
            base_phase: Phase::Startup,
            running_tools: HashMap::new(),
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
        self.activity_known = false;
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
            AgentEvent::ToolUse {
                tool_name,
                tool_use_id,
                ..
            } => {
                let model_bound = MODEL_BOUND_TOOLS.contains(&tool_name.as_str());
                self.running_tools.insert(tool_use_id.clone(), model_bound);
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
        let Some(sample) = self.tree.sample(pid).await else {
            self.activity_known = false;
            return;
        };
        if let Some(previous) = &self.sample {
            self.activity_known = true;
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

        let stuck = if since_event >= self.limits.hard_cap {
            Some(AgentRunnerError::InactivityStuck {
                minutes: since_event.as_secs() / 60,
                context: self.context(now),
            })
        } else if idle_for >= self.idle_limit(phase) {
            Some(AgentRunnerError::StreamTimeout {
                seconds: since_output.as_secs(),
                context: self.context(now),
            })
        } else {
            None
        };
        if let Some(err) = stuck {
            log::error!("❌ {}", err);
            return Err(err);
        }
        if since_event >= self.limits.warning && !self.warned {
            log::warn!(
                "⚠️  No activity for {} minutes {}",
                since_event.as_secs() / 60,
                self.context(now)
            );
            self.warned = true;
        }
        Ok(())
    }

    fn context(&self, now: Instant) -> SilenceContext {
        let activity = match self.last_tree_activity {
            Some(at) => TreeActivity::LastActive {
                seconds: now.saturating_duration_since(at).as_secs(),
            },
            None if self.activity_known => TreeActivity::Idle,
            None => TreeActivity::Unknown,
        };
        SilenceContext {
            phase: self.phase(),
            activity,
        }
    }

    fn phase(&self) -> Phase {
        if self.running_tools.is_empty() {
            self.base_phase
        } else if self.running_tools.values().all(|&model_bound| model_bound) {
            Phase::WaitingOnModel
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
        named_tool_use("Bash", id)
    }

    fn named_tool_use(name: &str, id: &str) -> AgentEvent {
        AgentEvent::ToolUse {
            tool_name: name.to_string(),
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
    fn test_model_bound_tools_count_as_waiting_on_model() {
        let complete = AgentEvent::MessageComplete {
            stop_reason: None,
            usage: None,
        };
        for name in MODEL_BOUND_TOOLS {
            let (mut dog, _) = watchdog(&[named_tool_use(name, "a"), complete.clone()]);
            assert_eq!(dog.phase(), Phase::WaitingOnModel, "{name}");
            // A process-backed tool running alongside takes over.
            dog.on_event(&tool_use("b"));
            assert_eq!(dog.phase(), Phase::RunningTool, "{name}");
            dog.on_event(&tool_result("b"));
            assert_eq!(dog.phase(), Phase::WaitingOnModel, "{name}");
        }
    }

    #[test]
    fn test_context_reports_phase_and_activity() {
        let (mut dog, start) = watchdog(&[tool_use("a")]);
        let now = start + secs(100);
        let text = |dog: &SilenceWatchdog| dog.context(now).to_string();
        assert_eq!(
            text(&dog),
            "while running a tool (process activity unknown)"
        );
        dog.activity_known = true;
        assert_eq!(text(&dog), "while running a tool (its processes were idle)");
        dog.last_tree_activity = Some(start + secs(90));
        assert_eq!(
            text(&dog),
            "while running a tool (its processes were last active 10 seconds ago)"
        );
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
            Err(AgentRunnerError::StreamTimeout { seconds, .. }) if seconds == STREAM_TIMEOUT_SECS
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
            Err(AgentRunnerError::StreamTimeout { seconds: 800, .. })
        ));

        dog.last_tree_activity = Some(start + secs(INACTIVITY_STUCK_SECS));
        assert!(dog.check(start + secs(INACTIVITY_STUCK_SECS - 1)).is_ok());
        assert!(matches!(
            dog.check(start + secs(INACTIVITY_STUCK_SECS)),
            Err(AgentRunnerError::InactivityStuck { minutes, .. }) if minutes == INACTIVITY_STUCK_SECS / 60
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
