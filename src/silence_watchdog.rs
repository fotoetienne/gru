//! Decides when an agent that has stopped printing is stuck.
//!
//! Silence alone doesn't mean an agent is stuck: agent CLIs print nothing
//! during a long build or a long reasoning turn. The watchdog combines how long
//! the agent has been silent, what it was doing when it went silent, and
//! whether its process tree is still using CPU or disk.

use crate::agent::{AgentEvent, LineScope};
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
/// subagents, which spend their time on model requests. `collab_tool_call` and
/// `sub_agent_activity` are Codex starting or waiting on a subagent.
/// `todo_list` is Codex's plan, an item that can stay open while the turn goes
/// on.
const MODEL_BOUND_TOOLS: &[&str] = &[
    "Agent",
    "Task",
    "collab_tool_call",
    "sub_agent_activity",
    "todo_list",
];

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

/// A tool call whose result hasn't arrived.
#[derive(Debug)]
struct RunningTool {
    /// Whether the tool is one of `MODEL_BOUND_TOOLS`.
    model_bound: bool,
    /// The subagent that made the call, or `None` for the main agent.
    subagent: Option<String>,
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
    /// When the process tree was last looked up.
    tree_tracked_at: Instant,
    /// Tool calls whose result hasn't arrived, by ID.
    running_tools: HashMap<String, RunningTool>,
    /// The subagent that wrote the current line, or `None` for the main agent.
    subagent: Option<String>,
    /// Whether subagents are running in the background. Their tool calls
    /// return at once, so they aren't in `running_tools`.
    background_agents: bool,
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
            tree_tracked_at: now,
            running_tools: HashMap::new(),
            subagent: None,
            background_agents: false,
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

    /// Records which conversation the current line belongs to. Call before
    /// `on_event` for the line's events.
    pub(crate) fn on_scope(&mut self, scope: LineScope) {
        self.subagent = scope.subagent;
        if let Some(running) = scope.background_agents {
            self.background_agents = running;
        }
    }

    /// Updates the phase from a parsed event.
    pub(crate) fn on_event(&mut self, event: &AgentEvent) {
        if self.subagent.is_some() {
            self.on_subagent_event(event);
            return;
        }
        match event {
            AgentEvent::ToolUse {
                tool_name,
                tool_use_id,
                ..
            } => {
                self.add_tool(tool_name, tool_use_id);
            }
            AgentEvent::ToolResult { tool_use_id, .. } => {
                self.remove_tool(tool_use_id);
                self.result_unanswered = true;
                self.base_phase = Phase::WaitingOnModel;
            }
            AgentEvent::Started { .. } | AgentEvent::Thinking { .. } => {
                // A new message (Claude) or turn (the other backends) means
                // the agent's earlier tool calls are over, even if a result
                // was never reported for one of them.
                self.clear_tools_in_scope();
                self.result_unanswered = false;
                self.base_phase = Phase::WaitingOnModel;
            }
            AgentEvent::TextDelta { .. } => {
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
            AgentEvent::Error { .. }
            | AgentEvent::ModelInfo { .. }
            | AgentEvent::Question { .. }
            | AgentEvent::Answer { .. }
            | AgentEvent::NoAnswer { .. }
            | AgentEvent::Ping => {}
        }
    }

    /// Updates a subagent's tool calls. The main agent's phase is unaffected:
    /// the subagent counts as running through its own open tool call or
    /// `background_agents`.
    fn on_subagent_event(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::ToolUse {
                tool_name,
                tool_use_id,
                ..
            } => self.add_tool(tool_name, tool_use_id),
            AgentEvent::ToolResult { tool_use_id, .. } => self.remove_tool(tool_use_id),
            AgentEvent::Started { .. } => self.clear_tools_in_scope(),
            _ => {}
        }
    }

    fn add_tool(&mut self, name: &str, id: &str) {
        let tool = RunningTool {
            model_bound: MODEL_BOUND_TOOLS.contains(&name),
            subagent: self.subagent.clone(),
        };
        self.running_tools.insert(id.to_string(), tool);
    }

    fn remove_tool(&mut self, id: &str) {
        self.running_tools.remove(id);
    }

    /// Forgets the open tool calls of whoever wrote the current line.
    fn clear_tools_in_scope(&mut self) {
        let subagent = &self.subagent;
        self.running_tools
            .retain(|_, tool| tool.subagent != *subagent);
    }

    /// Looks up the process tree if that hasn't happened for a poll interval.
    /// Only notes which processes belong to it; usage is compared within one
    /// silence, by `sample_activity`.
    pub(crate) async fn track_tree(&mut self, pid: Option<u32>, now: Instant) {
        if now.saturating_duration_since(self.tree_tracked_at) < self.limits.poll {
            return;
        }
        self.tree_tracked_at = now;
        if let Some(pid) = pid {
            self.tree.track(pid).await;
        }
    }

    /// Samples the process tree and records whether it worked since the
    /// previous sample. A failed sample counts as no activity, which leaves
    /// the idle limit measured from the agent's last output.
    pub(crate) async fn sample_activity(&mut self, pid: Option<u32>) {
        let Some(pid) = pid else { return };
        let sample = self.tree.sample(pid).await;
        self.tree_tracked_at = Instant::now();
        let Some(sample) = sample else {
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

    /// Records that a build of the agent is waiting for a job slot, because other
    /// Minions are using them all (see `build_jobs`). It may be idle until it gets
    /// one, so this counts as activity. The hard cap still applies.
    pub(crate) fn on_waiting_build(&mut self, now: Instant) {
        self.last_tree_activity = Some(now);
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
        if self.running_tools.values().any(|tool| !tool.model_bound) {
            Phase::RunningTool
        } else if self.background_agents || !self.running_tools.is_empty() {
            Phase::WaitingOnModel
        } else {
            self.base_phase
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

    fn scope(subagent: Option<&str>, background_agents: Option<bool>) -> LineScope {
        LineScope {
            subagent: subagent.map(str::to_string),
            background_agents,
        }
    }

    #[test]
    fn test_subagent_events_leave_other_tools_alone() {
        let started = AgentEvent::Started { usage: None };
        let complete = AgentEvent::MessageComplete {
            stop_reason: None,
            usage: None,
        };
        let (mut dog, _) = watchdog(&[
            named_tool_use("Agent", "a"),
            named_tool_use("Agent", "b"),
            complete.clone(),
        ]);

        // Subagent a runs a tool whose result is lost, then starts another
        // message and finishes. b is still open throughout.
        dog.on_scope(scope(Some("a"), None));
        dog.on_event(&started);
        dog.on_event(&tool_use("a1"));
        assert_eq!(dog.phase(), Phase::RunningTool);
        dog.on_event(&started);
        assert_eq!(dog.phase(), Phase::WaitingOnModel);
        dog.on_event(&complete);
        dog.on_scope(scope(None, None));
        dog.on_event(&tool_result("a"));
        dog.on_event(&complete);
        assert!(dog.running_tools.contains_key("b"));
        assert_eq!(dog.phase(), Phase::WaitingOnModel);
    }

    #[test]
    fn test_background_agents_count_as_waiting_on_model() {
        // The call returns at once and the main turn ends.
        let (mut dog, _) = watchdog(&[AgentEvent::Started { usage: None }]);
        dog.on_scope(scope(None, Some(true)));
        dog.on_event(&named_tool_use("Agent", "a"));
        dog.on_event(&tool_result("a"));
        dog.on_scope(scope(None, None));
        dog.on_event(&AgentEvent::TextDelta {
            text: "waiting".to_string(),
        });
        dog.on_event(&AgentEvent::MessageComplete {
            stop_reason: None,
            usage: None,
        });
        assert_eq!(dog.phase(), Phase::WaitingOnModel);
        dog.on_scope(scope(None, Some(false)));
        assert_eq!(dog.phase(), Phase::BetweenTurns);
    }

    #[test]
    fn test_new_turn_clears_lost_tool_call() {
        // Pi and Codex mark a turn with `Thinking`, not `Started`.
        let (dog, _) = watchdog(&[tool_use("lost"), AgentEvent::Thinking { text: None }]);
        assert_eq!(dog.phase(), Phase::WaitingOnModel);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_track_tree_waits_for_poll_interval() {
        let (mut dog, start) = watchdog(&[]);
        let pid = Some(std::process::id());
        dog.track_tree(pid, start + secs(POLL_INTERVAL_SECS - 1))
            .await;
        assert_eq!(dog.tree_tracked_at, start);
        let due = start + secs(POLL_INTERVAL_SECS);
        dog.track_tree(pid, due).await;
        assert_eq!(dog.tree_tracked_at, due);
        assert!(dog.sample.is_none(), "usage is only compared in a silence");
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
    fn test_waiting_build_is_not_idle_until_hard_cap() {
        let (mut dog, start) = watchdog(&[tool_use("a")]);
        for at in (30..INACTIVITY_STUCK_SECS).step_by(30) {
            dog.on_waiting_build(start + secs(at));
            assert!(dog.check(start + secs(at)).is_ok(), "{at}");
        }
        assert!(matches!(
            dog.check(start + secs(INACTIVITY_STUCK_SECS)),
            Err(AgentRunnerError::InactivityStuck { .. })
        ));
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
