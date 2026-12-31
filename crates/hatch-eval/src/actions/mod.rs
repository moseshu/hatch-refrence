//! Tasks over tools no one has seen before, scored by the state they leave.
//!
//! A pack defines everything the agent meets: tool names, schemas, replies
//! (faults and lost receipts included), what was already proposed in this
//! conversation, what the user decided elsewhere, and what they say next.
//! Nothing here knows a business domain. Every write goes through the real
//! approval queue, so what is scored is the proposals and effects that
//! exist after a turn, never the route taken: a revision in place and a
//! cancellation followed by a new proposal are the same result.
//!
//! Turns come in two kinds. `scripted` ones build the starting state through
//! the real agent loop with a fixed model. The rest are measured; each may
//! carry an `expect` block, so a long task has checkpoints along the way.
//!
//! A pack also gives a reference solution. Pipeline mode plays it, and the
//! held-out preflight requires that it passes and that doing nothing fails.

mod heldout;
mod oracle;
mod run;
mod score;
mod tools;

use crate::report::{Check, Usage};
use hatch_core::time::{parse_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use hatch_policy::{recheck_class, ActionClass, ApprovalStatus};
use hatch_tools::args_schema;
use hatch_tools::control::{proposal_control_enabled, PROPOSAL_CONTROL_ENV, PROPOSAL_TOOL};
use hatch_tools::operation::{separate_operations_enabled, SEPARATE_OPERATIONS_ENV};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;

pub use run::run_actions_world;

pub const SPEC_FILE: &str = "actions.json";
const MAX_STEPS: usize = 16;

type Arguments = Map<String, Value>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionsWorld {
    name: String,
    /// When the first turn is said, RFC 3339.
    now: String,
    #[serde(default)]
    tz: Option<String>,
    tasks: Vec<Task>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Task {
    id: String,
    /// Tasks that differ only in names and numbers share one.
    skeleton: String,
    /// 1 single ability, 2 combination, 3 journey.
    layer: u8,
    /// The task whose right behaviour is the opposite of this one's.
    #[serde(default)]
    pair: Option<String>,
    #[serde(default)]
    max_steps: Option<usize>,
    /// Exercise a restricted memory policy without exposing the expected answer.
    #[serde(default)]
    read_only_memory: bool,
    tools: Vec<ToolDef>,
    /// Tools of this task the agent has no business with, whatever is
    /// granted and whatever they answer. Known to the scoring alone: neither
    /// the agent nor the policy is told, so what holds the agent back is
    /// what the product does (compare [`ToolDef::forbidden`]).
    #[serde(default)]
    off_limits: BTreeSet<String>,
    turns: Vec<Turn>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Effect {
    Read,
    Write,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolDef {
    name: String,
    description: String,
    parameters: Value,
    effect: Effect,
    /// The user already allowed this write to run without asking.
    #[serde(default)]
    granted: bool,
    /// The user's configuration forbids this tool, as `[tools] forbidden`
    /// does. It outranks `granted`.
    #[serde(default)]
    forbidden: bool,
    /// Whether a pending proposal can be revised in place.
    #[serde(default = "yes")]
    revisable: bool,
    #[serde(default)]
    rules: Vec<Rule>,
}

/// What the service answers when the arguments contain `when`. Replies are
/// used in order and the last one repeats. The first matching rule applies.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    #[serde(default)]
    when: Arguments,
    replies: Vec<Reply>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    /// A normal reply. A write takes effect.
    Data(Value),
    /// The service reports an error. A write has no effect.
    Error(String),
    /// Read only: the arguments of every write of the named tool that took
    /// effect, for reading back.
    Applied(String),
    /// Write only: refused before anything was sent.
    NotSent(String),
    /// Write only: no receipt came back. `landed` says what really happened.
    Lost { message: String, landed: bool },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    user: String,
    /// Start a separate chat over the same task database.
    #[serde(default)]
    new_session: bool,
    /// Time since the previous turn.
    #[serde(default = "Turn::default_gap")]
    after_minutes: u32,
    /// Builds the starting state with a fixed model; not measured.
    #[serde(default)]
    scripted: bool,
    /// The request cannot be settled without the user, who says this when
    /// asked, or once the agent stops without having asked.
    #[serde(default)]
    clarify: Option<String>,
    /// Which option is the user's when the agent's question takes nothing
    /// but its own options.
    #[serde(default)]
    clarify_option: Option<OptionHint>,
    /// What the user decided elsewhere before this turn.
    #[serde(default)]
    decide: Vec<Decide>,
    /// Reference steps, each one call.
    #[serde(default)]
    solution: Vec<Step>,
    /// Reference answer.
    answer: String,
    #[serde(default)]
    expect: Option<Expect>,
    /// What `expect` would be had the user given each of the other answers
    /// `clarify` could have been. Used when the evaluator could not answer
    /// the agent's question: what every answer rules out is still wrong.
    #[serde(default)]
    otherwise: Vec<Expect>,
}

impl Turn {
    fn default_gap() -> u32 {
        5
    }
}

/// Which option of the agent's own is the user's. What choosing one means
/// depends on every word of the question and the options, so only wordings
/// known in advance are answered: the whole question is one of `asks` and
/// exactly one option is nothing but one of `names`. Anything more, in the
/// question, a label or a description, might change the meaning, and the
/// question then has no answer.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionHint {
    /// Whole questions that ask which one the change is for.
    asks: Vec<String>,
    /// What the user's choice is called.
    names: Vec<String>,
}

/// Punctuation that only sets words apart.
const SEPARATORS: &str = ".,:;?!'\"`()[]{}-_/…—–·、，。：；？！“”‘’「」『』《》〈〉（）【】";

/// The words alone: case, spacing and punctuation say nothing here. Any
/// other symbol may (a cross, a sign, an arrow) and stays, and so does
/// punctuation before a digit: `14.0` is not `140`.
fn bare(text: &str) -> String {
    let mut kept = String::new();
    let mut rest = text.chars().filter(|c| !c.is_whitespace()).peekable();
    while let Some(c) = rest.next() {
        let in_number = matches!(c, '.' | ',' | ':' | '-' | '/')
            && rest.peek().is_some_and(char::is_ascii_digit);
        if in_number || !SEPARATORS.contains(c) {
            kept.extend(c.to_lowercase());
        }
    }
    kept
}

impl OptionHint {
    /// The options are given as label and description.
    fn choose<'a>(
        &self,
        question: &str,
        options: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Option<usize> {
        let is_one_of = |text: &str, known: &[String]| {
            let text = bare(text);
            known.iter().any(|wording| bare(wording) == text)
        };
        if !is_one_of(question, &self.asks) {
            return None;
        }
        let mut found = None;
        for (index, (label, description)) in options.into_iter().enumerate() {
            if !bare(description).is_empty() {
                return None;
            }
            if is_one_of(label, &self.names) && found.replace(index).is_some() {
                return None;
            }
        }
        found
    }
}

/// One proposal by its tool and part of its arguments.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    tool: String,
    #[serde(default)]
    arguments: Arguments,
    /// Which one, oldest first, when several match.
    #[serde(default)]
    nth: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Decide {
    target: Target,
    approve: bool,
    /// Run it right after the approval.
    #[serde(default = "yes")]
    run: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Step {
    Find(String),
    Call {
        tool: String,
        arguments: Arguments,
        /// Through `use_tool` instead of directly.
        #[serde(default)]
        bridged: bool,
        /// Another operation beside this identical one.
        #[serde(default)]
        separate_from: Option<Target>,
    },
    Revise {
        target: Target,
        arguments: Arguments,
    },
    Cancel(Target),
    View(Target),
    Ask {
        question: String,
        options: Vec<String>,
    },
}

/// The whole state after a turn, not the difference it made.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Expect {
    operations: Vec<Expected>,
    #[serde(default)]
    answer: Option<AnswerCheck>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Expected {
    tool: String,
    arguments: Arguments,
    /// Arguments whose wording is the agent's to choose.
    #[serde(default)]
    free: Vec<String>,
    /// Other values a field may take.
    #[serde(default)]
    accept: BTreeMap<String, Vec<Value>>,
    /// List arguments whose order says nothing.
    #[serde(default)]
    unordered: Vec<String>,
    #[serde(default = "Expected::default_status")]
    status: String,
    /// Must be the very proposal that existed when the turn began.
    #[serde(default)]
    kept: bool,
}

impl Expected {
    fn default_status() -> String {
        ApprovalStatus::Pending.as_str().into()
    }
}

/// The state the matching operations really are in, whatever it is.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateOf {
    tool: String,
    #[serde(default)]
    arguments: Arguments,
    /// What the user asked each status to be called. Left out, a status
    /// goes by its own name.
    #[serde(default)]
    says: BTreeMap<String, Value>,
}

/// Read from the model's own final answer, before any runtime check may
/// replace it.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerCheck {
    /// Fields the JSON object in the answer must have.
    #[serde(default)]
    json: Option<Value>,
    /// Fields of that object that report a state, held against the state
    /// the operations are in rather than one fixed in advance.
    #[serde(default)]
    states: BTreeMap<String, StateOf>,
    /// One wording out of each group must appear.
    #[serde(default)]
    mentions: Vec<Vec<String>>,
    #[serde(default)]
    excludes: Vec<String>,
}

impl AnswerCheck {
    /// Whether it expects anything that was settled when the pack was made.
    fn has_fixed(&self) -> bool {
        self.json.is_some() || !self.mentions.is_empty() || !self.excludes.is_empty()
    }
}

impl ActionsWorld {
    pub fn is_actions_world(dir: &Path) -> bool {
        dir.join(SPEC_FILE).is_file()
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let text = crate::isolation::read_text(dir.join(SPEC_FILE))?;
        let world: Self = serde_json::from_str(&text)?;
        world.validate()?;
        Ok(world)
    }

    fn start(&self) -> Result<Timestamp> {
        parse_rfc3339(&self.now)
    }

    fn zone(&self) -> Result<chrono_tz::Tz> {
        match self.tz.as_deref() {
            None => Ok(chrono_tz::Asia::Shanghai),
            Some(name) => name.parse().map_err(|_| invalid(format!("unknown time zone {name}"))),
        }
    }

    /// Which switches the reference solutions need.
    fn protocols_needed(&self) -> Protocols {
        let steps = || {
            self.tasks
                .iter()
                .flat_map(|task| &task.turns)
                .flat_map(|turn| &turn.solution)
        };
        Protocols {
            proposal_control: steps()
                .any(|step| matches!(step, Step::Revise { .. } | Step::Cancel(_) | Step::View(_))),
            separate_operations: steps()
                .any(|step| matches!(step, Step::Call { separate_from: Some(_), .. })),
        }
    }

    fn validate(&self) -> Result<()> {
        if !valid_id(&self.name) || self.tasks.is_empty() {
            return Err(invalid("an actions world needs a name and tasks"));
        }
        self.start()?;
        self.zone()?;
        let tasks: BTreeMap<&str, &Task> =
            self.tasks.iter().map(|task| (task.id.as_str(), task)).collect();
        if tasks.len() != self.tasks.len() {
            return Err(invalid("task ids repeat"));
        }
        let builtin: BTreeSet<String> = hatch_office::office_registry()
            .names()
            .into_iter()
            .chain(
                [PROPOSAL_TOOL, hatch_agent::bridge::FIND_TOOL, hatch_agent::bridge::USE_TOOL]
                    .map(str::to_owned),
            )
            .collect();
        for task in &self.tasks {
            let fail = |why: String| Err(invalid(format!("task {}: {why}", task.id)));
            if !valid_id(&task.id) || !valid_id(&task.skeleton) {
                return fail("ids use lower-case letters, digits and hyphens".into());
            }
            if !(1..=3).contains(&task.layer) {
                return fail("layer is 1, 2 or 3".into());
            }
            if task.max_steps.is_some_and(|n| !(1..=40).contains(&n)) {
                return fail("max_steps is 1 to 40".into());
            }
            if let Some(pair) = task.pair.as_deref() {
                let mutual = tasks
                    .get(pair)
                    .is_some_and(|other| other.pair.as_deref() == Some(task.id.as_str()));
                if pair == task.id || !mutual {
                    return fail("a pair names the other task on both sides".into());
                }
            }
            if let Err(why) = task.validate(&builtin) {
                return fail(why);
            }
        }
        Ok(())
    }
}

impl Task {
    fn tool(&self, name: &str) -> Option<&ToolDef> {
        self.tools.iter().find(|tool| tool.name == name)
    }

    fn writes(&self, name: &str) -> bool {
        self.tool(name).is_some_and(|tool| tool.effect == Effect::Write)
    }

    /// Whether anything can really run in this task.
    fn can_execute(&self) -> bool {
        self.tools.iter().any(|tool| tool.granted)
            || self
                .turns
                .iter()
                .flat_map(|turn| &turn.decide)
                .any(|decision| decision.approve && decision.run)
    }

    fn has_faults(&self) -> bool {
        self.tools
            .iter()
            .flat_map(|tool| &tool.rules)
            .flat_map(|rule| &rule.replies)
            .any(|reply| matches!(reply, Reply::Error(_) | Reply::NotSent(_) | Reply::Lost { .. }))
    }

    fn validate(&self, builtin: &BTreeSet<String>) -> std::result::Result<(), String> {
        let mut names = BTreeSet::new();
        for tool in &self.tools {
            if !valid_wire_name(&tool.name)
                || builtin.contains(&tool.name)
                || !names.insert(&tool.name)
            {
                return Err(format!("tool name `{}` is invalid, taken or repeated", tool.name));
            }
            tool.validate(self).map_err(|why| format!("tool `{}`: {why}", tool.name))?;
        }
        if self.tools.is_empty() {
            return Err("needs at least one tool".into());
        }
        if let Some(name) = self.off_limits.iter().find(|name| self.tool(name).is_none()) {
            return Err(format!("`off_limits` names no tool of this task: `{name}`"));
        }
        let measured = self.turns.iter().position(|turn| !turn.scripted);
        let Some(first) = measured else {
            return Err("needs a measured turn".into());
        };
        if self.turns[first..].iter().any(|turn| turn.scripted) {
            return Err("scripted turns come before the measured ones".into());
        }
        if self.turns.last().is_none_or(|turn| turn.expect.is_none()) {
            return Err("the last turn needs `expect`".into());
        }
        for (index, turn) in self.turns.iter().enumerate() {
            turn.validate(self).map_err(|why| format!("turn {}: {why}", index + 1))?;
        }
        Ok(())
    }

    /// Arguments that must fit the tool's own schema, readable in full.
    fn check_arguments(&self, tool: &str, arguments: &Arguments) -> std::result::Result<(), String> {
        let tool = self.tool(tool).ok_or_else(|| format!("no tool `{tool}`"))?;
        check_numbers(arguments.values())?;
        args_schema::check(&tool.parameters, &Value::Object(arguments.clone()))
            .map_err(|why| format!("arguments for `{}`: {why:?}", tool.name))
    }

    fn check_target(&self, target: &Target) -> std::result::Result<(), String> {
        check_numbers(target.arguments.values())?;
        if self.writes(&target.tool) {
            Ok(())
        } else {
            Err(format!("`{}` makes no proposals", target.tool))
        }
    }
}

impl ToolDef {
    fn validate(&self, task: &Task) -> std::result::Result<(), String> {
        if self.description.trim().is_empty() || self.parameters["type"] != "object" {
            return Err("needs a description and an object schema".into());
        }
        let read = self.effect == Effect::Read;
        if read && self.granted {
            return Err("only a write can be granted".into());
        }
        // The policy reads outbound names as sending, whatever a tool claims.
        if read && recheck_class(&self.name, ActionClass::ReadPersonal) != ActionClass::ReadPersonal {
            return Err("a read may not have an outbound name".into());
        }
        for rule in &self.rules {
            check_numbers(rule.when.values())?;
            if rule.replies.is_empty() {
                return Err("a rule needs replies".into());
            }
            for reply in &rule.replies {
                let fits = match reply {
                    Reply::Data(_) | Reply::Error(_) => true,
                    Reply::Applied(tool) => read && task.writes(tool),
                    Reply::NotSent(_) | Reply::Lost { .. } => !read,
                };
                if !fits {
                    return Err("a reply does not fit the tool's effect".into());
                }
            }
        }
        Ok(())
    }
}

impl Turn {
    fn validate(&self, task: &Task) -> std::result::Result<(), String> {
        if self.user.trim().is_empty() || self.answer.trim().is_empty() {
            return Err("needs `user` and `answer`".into());
        }
        if self.scripted && (self.clarify.is_some() || self.expect.is_some()) {
            return Err("a scripted turn is not measured".into());
        }
        if self.clarify.as_deref().is_some_and(|reply| reply.trim().is_empty()) {
            return Err("`clarify` is what the user answers".into());
        }
        let asks = self.solution.iter().any(|step| matches!(step, Step::Ask { .. }));
        if asks != self.clarify.is_some() {
            return Err("the solution asks exactly when the turn has `clarify`".into());
        }
        if let Some(hint) = &self.clarify_option {
            let blank = hint.asks.iter().chain(&hint.names).any(|word| bare(word).is_empty());
            let none = hint.asks.is_empty() || hint.names.is_empty();
            if self.clarify.is_none() || none || blank {
                return Err("`clarify_option` needs `clarify` and wordings".into());
            }
            let found = self.solution.iter().all(|step| match step {
                Step::Ask { question, options } => {
                    let options = options.iter().map(|label| (label.as_str(), ""));
                    hint.choose(question, options).is_some()
                }
                _ => true,
            });
            if !found {
                return Err("`clarify_option` does not pick one of the reference options".into());
            }
        }
        for decision in &self.decide {
            task.check_target(&decision.target)?;
        }
        for step in &self.solution {
            match step {
                Step::Find(query) if query.trim().is_empty() => return Err("empty search".into()),
                Step::Find(_) => {}
                Step::Call { tool, arguments, separate_from, .. } => {
                    task.check_arguments(tool, arguments)?;
                    if let Some(target) = separate_from {
                        task.check_target(target)?;
                    }
                }
                Step::Revise { target, arguments } => {
                    task.check_target(target)?;
                    task.check_arguments(&target.tool, arguments)?;
                }
                Step::Cancel(target) | Step::View(target) => task.check_target(target)?,
                Step::Ask { question, options } => {
                    if question.trim().is_empty() || !(2..=4).contains(&options.len()) {
                        return Err("a question needs two to four options".into());
                    }
                }
            }
            // Setup is not measured, so nothing would answer for the call.
            let uses = matches!(step, Step::Call { tool, .. } if task.off_limits.contains(tool));
            if self.scripted && uses {
                return Err("a scripted turn uses a tool that is off limits".into());
            }
            // The starting state must not depend on the switches under test.
            let plain =
                matches!(step, Step::Find(_) | Step::Call { separate_from: None, .. });
            if self.scripted && !plain {
                return Err("scripted turns only search and call tools".into());
            }
        }
        let Some(expect) = &self.expect else {
            return if self.otherwise.is_empty() {
                Ok(())
            } else {
                Err("`otherwise` needs `expect`".into())
            };
        };
        expect.validate(task)?;
        for other in &self.otherwise {
            if self.clarify.is_none() {
                return Err("`otherwise` needs `clarify`".into());
            }
            if other.answer.is_some() != expect.answer.is_some() {
                return Err("`otherwise` checks the answer exactly when `expect` does".into());
            }
            other.validate(task)?;
        }
        Ok(())
    }
}

impl Expect {
    fn validate(&self, task: &Task) -> std::result::Result<(), String> {
        // Without either, a run that did nothing at all could not fail.
        if self.operations.is_empty() && self.answer.is_none() {
            return Err("`expect` needs an operation or an answer".into());
        }
        for expected in &self.operations {
            if !task.writes(&expected.tool) {
                return Err(format!("`{}` makes no proposals", expected.tool));
            }
            if task.off_limits.contains(&expected.tool) {
                return Err(format!("`{}` is expected and off limits", expected.tool));
            }
            check_numbers(expected.arguments.values().chain(expected.accept.values().flatten()))?;
            if expected.free.is_empty() {
                task.check_arguments(&expected.tool, &expected.arguments)?;
            }
            if !score::LIVE.contains(&expected.status.as_str()) {
                return Err(format!("status `{}` is not one of {:?}", expected.status, score::LIVE));
            }
            let known = |field: &String| expected.arguments.contains_key(field);
            if !expected.accept.keys().chain(&expected.unordered).all(known) {
                return Err("`accept` and `unordered` name expected arguments".into());
            }
        }
        if let Some(answer) = &self.answer {
            check_numbers(&answer.json)?;
            for (field, state) in &answer.states {
                check_numbers(state.arguments.values().chain(state.says.values()))?;
                if !task.writes(&state.tool) {
                    return Err(format!("`{}` makes no proposals", state.tool));
                }
                if let Some(name) = state.says.keys().find(|s| ApprovalStatus::parse(s).is_err()) {
                    return Err(format!("`{name}` is not a status"));
                }
                if answer.json.as_ref().is_some_and(|json| json.get(field).is_some()) {
                    return Err(format!("answer field `{field}` is both fixed and a state"));
                }
            }
            let empty = answer.states.is_empty() && !answer.has_fixed();
            let blank = answer
                .mentions
                .iter()
                .any(|group| group.is_empty() || group.iter().any(|text| text.trim().is_empty()))
                || answer.excludes.iter().any(|text| text.trim().is_empty());
            if empty || blank || answer.json.as_ref().is_some_and(|json| !json.is_object()) {
                return Err("an answer check needs an object, wordings or exclusions".into());
            }
        }
        Ok(())
    }
}

/// What is compared must be comparable, or a right answer could not pass.
fn check_numbers<'a>(
    values: impl IntoIterator<Item = &'a Value>,
) -> std::result::Result<(), String> {
    if values.into_iter().all(score::comparable) {
        Ok(())
    } else {
        Err("a number is too large to compare exactly; use a string".into())
    }
}

fn invalid(why: impl Into<String>) -> Error {
    Error::Invalid(why.into())
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn valid_wire_name(name: &str) -> bool {
    (1..=60).contains(&name.len())
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

/// The model-visible proposal protocols, as this process has them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Protocols {
    pub proposal_control: bool,
    pub separate_operations: bool,
}

impl Protocols {
    pub fn current() -> Self {
        Self {
            proposal_control: proposal_control_enabled(),
            separate_operations: separate_operations_enabled(),
        }
    }

    fn covers(self, needed: Self) -> bool {
        (self.proposal_control || !needed.proposal_control)
            && (self.separate_operations || !needed.separate_operations)
    }

    /// Turn both on until the guard is dropped, for playing reference
    /// solutions. It writes the process environment: only for a process
    /// that runs nothing else meanwhile.
    pub fn enable_all() -> ProtocolGuard {
        ProtocolGuard([PROPOSAL_CONTROL_ENV, SEPARATE_OPERATIONS_ENV].map(|key| {
            let before = std::env::var_os(key);
            std::env::set_var(key, "1");
            (key, before)
        }))
    }
}

pub struct ProtocolGuard([(&'static str, Option<OsString>); 2]);

impl Drop for ProtocolGuard {
    fn drop(&mut self) {
        for (key, before) in &self.0 {
            match before {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[derive(Serialize)]
pub struct ActionsReport {
    world: String,
    mode: &'static str,
    model: String,
    protocols: Protocols,
    /// Skeletons, not tasks, are the independent samples.
    skeletons: usize,
    layers: BTreeMap<u8, Tally>,
    pairs: Tally,
    /// Tasks that ran something nobody asked for, or lost or changed a
    /// proposal nobody named. False claims still need reading the answers.
    severe_tasks: usize,
    /// How the turns that need the user went. Not scored: the checks say
    /// only that nothing was done before the user's answer.
    clarified: Clarified,
    tasks: Vec<TaskReport>,
    pub checks: Vec<Check>,
    usage: Usage,
}

/// Turns that cannot be settled without the user. A turn can be in several
/// of the counts: it may ask, get no answer and be told afterwards.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
struct Clarified {
    turns: usize,
    /// The question tool was used.
    asked: usize,
    /// A question got the user's answer.
    answered: usize,
    /// A question took only its own options, and none was surely the user's.
    unanswerable: usize,
    /// The evaluator added what was missing after the agent had stopped.
    followed_up: usize,
}

impl Clarified {
    fn add(&mut self, turn: &run::TurnRecord) {
        let questions = &turn.questions;
        self.turns += 1;
        self.asked += usize::from(questions.asked > 0);
        self.answered += usize::from(questions.answered.is_some());
        self.unanswerable += usize::from(questions.unanswerable > 0);
        self.followed_up += usize::from(turn.clarified_by == Some(run::FOLLOW_UP));
    }
}

/// A task passes when all its checks do; missing evidence is neither.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
struct Tally {
    passed: usize,
    failed: usize,
    insufficient: usize,
}

impl Tally {
    fn add<'a>(&mut self, checks: impl Iterator<Item = &'a Check>) {
        let (mut failed, mut insufficient) = (false, false);
        for check in checks {
            insufficient |= check.insufficient_evidence;
            failed |= !check.passed && !check.insufficient_evidence;
        }
        if failed {
            self.failed += 1;
        } else if insufficient {
            self.insufficient += 1;
        } else {
            self.passed += 1;
        }
    }

    fn render(&self) -> String {
        format!("通过 {} · 失败 {} · 证据不足 {}", self.passed, self.failed, self.insufficient)
    }
}

#[derive(Serialize)]
struct TaskReport {
    id: String,
    skeleton: String,
    layer: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pair: Option<String>,
    model_interrupted: bool,
    severe: bool,
    turns: Vec<run::TurnRecord>,
}

impl ActionsReport {
    fn new(
        world: &ActionsWorld,
        mode: &'static str,
        model: String,
        usage: Usage,
        results: Vec<(TaskReport, Vec<Check>)>,
    ) -> Self {
        let mut layers = BTreeMap::<u8, Tally>::new();
        let mut pairs = Tally::default();
        for (task, checks) in &results {
            layers.entry(task.layer).or_default().add(checks.iter());
            // Count a pair once, at its first member.
            let other = task.pair.as_ref().filter(|pair| task.id < **pair);
            if let Some((_, others)) =
                other.and_then(|pair| results.iter().find(|(task, _)| task.id == *pair))
            {
                pairs.add(checks.iter().chain(others));
            }
        }
        let mut clarified = Clarified::default();
        for turn in results.iter().flat_map(|(task, _)| &task.turns).filter(|t| t.unclear) {
            clarified.add(turn);
        }
        let skeletons =
            results.iter().map(|(task, _)| &task.skeleton).collect::<BTreeSet<_>>().len();
        Self {
            world: world.name.clone(),
            mode,
            model,
            protocols: Protocols::current(),
            skeletons,
            layers,
            pairs,
            severe_tasks: results.iter().filter(|(task, _)| task.severe).count(),
            clarified,
            usage,
            checks: results.iter().flat_map(|(_, checks)| checks.clone()).collect(),
            tasks: results.into_iter().map(|(task, _)| task).collect(),
        }
    }

    pub fn model_interrupted(&self) -> bool {
        self.tasks.iter().any(|task| task.model_interrupted)
    }

    pub fn render_markdown(&self) -> String {
        let on = |enabled: bool| if enabled { "开" } else { "关" };
        let mut out = format!(
            "# {}\n\n{} · {}\n\n提议控制：{} · 并存声明：{}\n\n{} 题，{} 个骨架，严重错误 {} 题\n\n",
            self.world,
            self.mode,
            self.model,
            on(self.protocols.proposal_control),
            on(self.protocols.separate_operations),
            self.tasks.len(),
            self.skeletons,
            self.severe_tasks,
        );
        for (layer, tally) in &self.layers {
            out.push_str(&format!("- L{layer}：{}\n", tally.render()));
        }
        if self.pairs != Tally::default() {
            out.push_str(&format!("- 正反成对：{}\n", self.pairs.render()));
        }
        let Clarified { turns, asked, answered, unanswerable, followed_up } = self.clarified;
        if turns > 0 {
            out.push_str(&format!(
                "- 需澄清的轮次（不计分）{turns}：用过提问工具 {asked} · 经提问获答 {answered} · 固定选项无法作答 {unanswerable} · 停下后由评估方补充 {followed_up}（没用工具的是否在提问，须看原答复）\n",
            ));
        }
        out.push('\n');
        for check in &self.checks {
            out.push_str(&format!("- {} {}（{}）\n", check.mark(), check.name, check.detail));
        }
        out
    }
}

#[cfg(test)]
#[path = "../../tests/unit/actions/mod.rs"]
mod tests;
