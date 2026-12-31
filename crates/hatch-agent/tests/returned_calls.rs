//! An action sent back because its arguments need changing ran nothing:
//! the turn treats it as open work, with one review before it ends. A
//! denial, a failure of a running tool, or a lookup is not open work.
//!
//! The tool here is a stand-in; nothing depends on what it is for. Its class
//! needs no outside evidence, so no grading call joins the script.

use hatch_agent::{AgentConfig, StopReason, TurnReport};
use hatch_core::{Error, Result};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatResponse, Role, Router, ToolSpec};
use hatch_policy::ActionClass;
use hatch_test_support::agent::{call, Harness};
use hatch_tools::{PlannedAction, Tool, ToolContext, ToolOutput};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

/// Accepts levels 1 to 5 and records each one it applied.
struct Dial {
    class: ActionClass,
    applied: Arc<Mutex<Vec<u64>>>,
}

impl Tool for Dial {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "dial_set".into(),
            description: "Set the dial to a level.".into(),
            parameters: json!({"type": "object", "properties": {"level": {"type": "integer"}}}),
        }
    }
    fn class(&self) -> ActionClass {
        self.class
    }
    fn plan(&self, args: &Value, _ctx: &ToolContext) -> Result<PlannedAction> {
        match args["level"].as_u64() {
            Some(0) => Err(Error::Denied("level 0 is locked".into())),
            Some(level) if level > 5 && level != 9 => {
                Err(Error::Invalid(format!("`level` is {level}; use 1 to 5")))
            }
            _ => Ok(PlannedAction {
                summary: "dial".into(),
                ..Default::default()
            }),
        }
    }
    fn call(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let level = args["level"].as_u64().unwrap_or_default();
        if level == 9 {
            return Err(Error::Invalid("the dial jammed part-way".into()));
        }
        self.applied.lock().unwrap().push(level);
        Ok(ToolOutput::system(format!("dial at {level}")))
    }
}

fn set(id: &str, level: u64) -> ChatResponse {
    ChatResponse::calls(vec![call(id, "dial_set", json!({"level": level}))])
}

/// The turn's report, the levels applied, and the self-check messages.
fn run(class: ActionClass, script: Vec<ChatResponse>) -> (TurnReport, Vec<u64>, Vec<String>) {
    let applied = Arc::new(Mutex::new(Vec::new()));
    let mut harness = Harness::new();
    harness.tools.register(Arc::new(Dial {
        class,
        applied: applied.clone(),
    }));
    let model = Arc::new(ScriptedModel::ok("m", script));
    let (report, _) = harness.run(
        Router::single(model.clone()),
        AgentConfig::default(),
        "Turn the dial up.",
    );
    let requests = model.requests();
    let notes = requests
        .last()
        .unwrap()
        .messages
        .iter()
        .filter(|m| m.role == Role::User)
        .map(|m| m.text_content())
        .filter(|text| text.contains("System self-check"))
        .collect();
    let levels = applied.lock().unwrap().clone();
    (report, levels, notes)
}

#[test]
fn giving_up_on_a_returned_action_gets_one_review_and_can_be_corrected() {
    let (report, levels, notes) = run(
        ActionClass::DraftMessage,
        vec![
            set("1", 7),
            ChatResponse::text("I could not set it."),
            set("2", 5),
            ChatResponse::text("The dial is at 5."),
        ],
    );
    assert_eq!(report.stop, StopReason::Answered);
    assert_eq!(report.answer.as_deref(), Some("The dial is at 5."));
    assert_eq!(levels, vec![5]);
    assert_eq!(notes.len(), 1);
    // It is open work with its reason, not a write that failed.
    assert!(
        notes[0].contains("dial_set was returned, nothing ran"),
        "{}",
        notes[0]
    );
    assert!(notes[0].contains("use 1 to 5"), "{}", notes[0]);
    assert!(!notes[0].contains("execution failed"), "{}", notes[0]);
}

#[test]
fn the_model_may_leave_a_returned_action_undone() {
    let (report, levels, notes) = run(
        ActionClass::DraftMessage,
        vec![
            set("1", 7),
            ChatResponse::text("Done."),
            ChatResponse::text("Not set: the level is out of range."),
        ],
    );
    assert_eq!(
        report.answer.as_deref(),
        Some("Not set: the level is out of range.")
    );
    assert!(levels.is_empty());
    assert_eq!(notes.len(), 1);
}

#[test]
fn a_corrected_action_is_no_longer_open() {
    let (_, levels, notes) = run(
        ActionClass::DraftMessage,
        vec![
            set("1", 7),
            set("2", 4),
            ChatResponse::text("The dial is at 4."),
            ChatResponse::text("The dial is at 4."),
        ],
    );
    assert_eq!(levels, vec![4]);
    assert_eq!(notes.len(), 1);
    assert!(!notes[0].contains("was returned"), "{}", notes[0]);
}

#[test]
fn a_denial_or_a_failure_while_running_is_not_offered_for_correction() {
    for level in [0, 9] {
        let (_, levels, notes) = run(
            ActionClass::DraftMessage,
            vec![
                set("1", level),
                ChatResponse::text("It did not work."),
                ChatResponse::text("It did not work."),
            ],
        );
        assert!(levels.is_empty());
        assert!(
            notes.iter().all(|note| !note.contains("was returned")),
            "{level}: {notes:?}"
        );
    }
}

#[test]
fn a_returned_lookup_leaves_nothing_undone() {
    let (report, _, notes) = run(
        ActionClass::ReadPersonal,
        vec![set("1", 7), ChatResponse::text("No such level.")],
    );
    assert_eq!(report.answer.as_deref(), Some("No such level."));
    assert!(notes.is_empty());
}
