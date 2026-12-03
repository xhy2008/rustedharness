//! The mission: one sentence naming what this session has to achieve.
//!
//! A task list costs the model a schema to fill in and every step to keep
//! accurate; what the chase actually needs is the goal and whether it is
//! reached. So there is exactly one field for the goal and one flag for
//! "done", and the harness nags while a goal exists that is neither.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::Result;
use crate::tools::{parse_args, schema_of, Tool, ToolContext, ToolOutput};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mission {
    /// Empty means no mission was stated.
    pub goal: String,
    pub done: bool,
}

impl Mission {
    /// A goal was stated and has not been marked reached: the state the chase
    /// exists for.
    pub fn active(&self) -> bool {
        !self.goal.trim().is_empty() && !self.done
    }

    pub fn status(&self) -> &'static str {
        if self.goal.trim().is_empty() {
            "none"
        } else if self.done {
            "done"
        } else {
            "in progress"
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct MissionStore {
    mission: Arc<Mutex<Mission>>,
}

impl MissionStore {
    pub fn new(mission: Mission) -> Self {
        Self {
            mission: Arc::new(Mutex::new(mission)),
        }
    }

    pub fn snapshot(&self) -> Mission {
        self.mission.lock().unwrap().clone()
    }

    /// Install the mission a resumed session was closed with.
    pub fn restore(&self, mission: Mission) {
        *self.mission.lock().unwrap() = mission;
    }

    pub fn set(&self, goal: String, done: bool) -> Mission {
        let mut current = self.mission.lock().unwrap();
        *current = Mission { goal, done };
        current.clone()
    }

    /// The user-role message injected when the agent stops with the goal
    /// unreached.
    pub fn chase_message(&self) -> Option<String> {
        let mission = self.snapshot();
        if !mission.active() {
            return None;
        }
        Some(format!(
            "任务目标尚未完成：\n{}\n\n继续执行，达到目标后调用 mission(goal=\"…\", done=true)。",
            mission.goal
        ))
    }

    pub fn render(&self) -> String {
        let mission = self.snapshot();
        if mission.goal.trim().is_empty() {
            return "(no mission)".to_string();
        }
        format!("goal: {}\nstatus: {}", mission.goal, mission.status())
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MissionArgs {
    /// Final goal, one sentence.
    pub goal: String,
    /// true when the goal is reached.
    pub done: bool,
}

pub struct MissionTool;

#[async_trait]
impl Tool for MissionTool {
    fn name(&self) -> &str {
        "mission"
    }

    fn description(&self) -> String {
        "State the final goal of this session, one sentence: call once with done=false \
         before starting, and again with the same goal and done=true when it is reached. \
         While a goal is stated and not done, stopping early triggers a reminder."
            .to_string()
    }

    fn schema(&self) -> Value {
        schema_of::<MissionArgs>()
    }

    async fn run(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput> {
        let args: MissionArgs = parse_args(args)?;
        if args.goal.trim().is_empty() {
            return Err(crate::error::HarnessError::tool(
                "E_INVALID_ARGUMENT",
                "goal must not be empty",
            ));
        }
        let mission = ctx.mission.set(args.goal, args.done);
        ctx.emit(crate::protocol::HarnessEvent::MissionUpdated {
            goal: mission.goal.clone(),
            done: mission.done,
        });
        Ok(
            ToolOutput::ok(ctx.mission.render()).with_metadata(serde_json::json!({
                "goal": mission.goal,
                "done": mission.done,
                "status": mission.status(),
            })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stated_goal_is_active_until_done() {
        let store = MissionStore::new(Mission::default());
        assert!(store.chase_message().is_none());
        let mission = store.set("ship the release".into(), false);
        assert!(mission.active());
        assert_eq!(mission.status(), "in progress");
        let chase = store.chase_message().unwrap();
        assert!(chase.contains("ship the release"));
        let mission = store.set(String::new(), false);
        assert!(!mission.active());
    }

    #[test]
    fn completing_keeps_the_goal_and_stops_the_chase() {
        let store = MissionStore::new(Mission {
            goal: "ship it".into(),
            done: false,
        });
        let mission = store.set("ship it".into(), true);
        assert_eq!(mission.goal, "ship it");
        assert!(mission.done);
        assert!(store.chase_message().is_none());
    }

    /// A session file can carry `done` from a goal that is no longer there.
    /// "done" with an empty goal would be a claim nobody made, so an empty goal
    /// outranks the flag.
    #[test]
    fn an_empty_goal_is_no_mission_even_when_flagged_done() {
        let mission = Mission {
            goal: "  ".into(),
            done: true,
        };
        assert!(!mission.active());
        assert_eq!(mission.status(), "none");
    }
}
