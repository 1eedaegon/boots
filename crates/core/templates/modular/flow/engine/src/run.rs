//! One run of a flow, as it is kept.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::access::Member;
use crate::spec::Step;
use crate::tx::Author;

/// Where runs are kept.
pub(crate) const RUNS: &str = "_run";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Something of it is being done.
    Running,
    /// It waits for a signal or a person.
    Waiting,
    Done,
    /// A step failed, and what was done before it is being undone.
    Undoing,
    /// A step failed, and nothing of it is left.
    Failed,
}

impl State {
    pub fn ended(self) -> bool {
        matches!(self, Self::Done | Self::Failed)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepState {
    #[default]
    Todo,
    Running,
    Waiting,
    Done,
    /// Nothing led to it.
    Skipped,
    Failed,
    Undoing,
    Undone,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StepRun {
    pub state: StepState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub out: Value,
    #[serde(skip_serializing_if = "is_zero")]
    pub attempt: u32,
    /// When it is given up on, or tried again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_at: Option<i64>,
    /// Whether the call is still to be made, by a process that works.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub left: bool,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub flow: String,
    pub by: String,
    pub role: String,
    /// The organization it runs for, and what whoever started it was there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member: Option<Member>,
    /// The API key that started it, which `by` made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// What the run is about: the `{id}` of its route, the record its event
    /// tells of, or else the run's own id.
    pub about: String,
    pub params: IndexMap<String, String>,
    pub input: Value,
    pub state: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub steps: IndexMap<String, StepRun>,
    /// The steps as they were when the run started: a run goes on as it began,
    /// whatever `app.yaml` says by then.
    pub plan: Vec<Step>,
    /// How many events led to it, one after another.
    pub depth: u32,
    pub started_at: i64,
}

impl Run {
    pub fn step(&self, name: &str) -> Option<&StepRun> {
        self.steps.get(name)
    }

    pub fn org(&self) -> Option<&str> {
        self.member.as_ref().map(|member| member.org.as_str())
    }

    /// Who writes when the run `run_id` does.
    pub fn author(&self, run_id: &str) -> Author {
        Author {
            by: self.by.clone(),
            key: self.key.clone(),
            run: Some(run_id.to_owned()),
            org: self.org().map(str::to_owned),
        }
    }

    /// When it is to be looked at next: soon if it goes on, at the first
    /// timeout if it waits, never once it ended.
    pub fn due_at(&self) -> Option<i64> {
        if self.state.ended() {
            return None;
        }
        self.steps.values().filter_map(|step| step.due_at).min()
    }
}
