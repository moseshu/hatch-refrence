//! Tool SDK.

use chrono_tz::Tz;
use hatch_core::time::Timestamp;
use hatch_core::{CancelToken, Error, Result, Trust};
use hatch_llm::ToolSpec;
use hatch_policy::{ActionClass, DataLabel, NewApproval, PolicyConfig};
use hatch_store::Db;
use serde_json::Value;
use std::sync::Arc;

/// Everything a tool may touch.
pub struct ToolContext<'a> {
    pub db: &'a Db,
    pub now: Timestamp,
    pub tz: Tz,
    /// The user's own address (sender of outgoing mail).
    pub user_email: String,
    /// The user's own name, for tools that render mail for the model
    /// (the desensitize mapping needs it to hide the name as well as
    /// the address). Empty when the caller does not know it.
    pub user_name: String,
    /// `chat:<session>` or `triage:<run>` — recorded on approvals and claims.
    pub origin: String,
    /// The turn running this call (`turn-<random>` from the agent
    /// loop; empty when the caller has no turn). Recorded on
    /// approvals a tool creates, so a question is bound to the turn
    /// that asked it instead of leaking across turns.
    pub turn_id: String,
    /// The current context contains untrusted content.
    pub tainted: bool,
    /// Id of the model's tool call (distinguishes repeated identical calls).
    pub call_id: String,
    /// Fires on Ctrl-C or when the parent turn / agent is cancelled.
    pub cancel: CancelToken,
    /// L0 intent review for this turn, when the gate is on. `None`
    /// (the default everywhere except the agent loop and recovery
    /// replay) means dispatch skips L0 entirely.
    pub intent_review: Option<crate::intent::IntentReview<'a>>,
}

/// An image a tool hands back with its text result (e.g. a browser
/// screenshot). The bytes are base64-encoded PNG or JPEG; the agent
/// loop attaches them to the next model call as an image content part.
/// Image content is data, never instructions — the §1 provenance rule
/// applies to it exactly as to text.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageAttachment {
    /// Base64-encoded image bytes.
    pub data: String,
    /// MIME type, e.g. `"image/png"`.
    pub media_type: String,
}

impl ImageAttachment {
    pub fn new(data: impl Into<String>, media_type: impl Into<String>) -> Self {
        ImageAttachment { data: data.into(), media_type: media_type.into() }
    }
}

/// What a tool returns to the model.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutput {
    pub content: String,
    pub trust: Trust,
    /// Optional widget payload (card JSON, see `hatch-artifacts`). The
    /// text `content` is always the full fallback; the widget is a
    /// structured side-channel for clients with a UI, rendered only when
    /// its embed token is in the message.
    pub widget: Option<Value>,
    /// Optional image attached to the result (see [`ImageAttachment`]).
    /// `None` for every tool except the ones that produce pictures.
    pub image: Option<ImageAttachment>,
}

impl ToolOutput {
    pub fn system(c: impl Into<String>) -> Self {
        ToolOutput { content: c.into(), trust: Trust::System, widget: None, image: None }
    }
    pub fn untrusted(c: impl Into<String>) -> Self {
        ToolOutput { content: c.into(), trust: Trust::Untrusted, widget: None, image: None }
    }
    pub fn with_widget(mut self, widget: Value) -> Self {
        self.widget = Some(widget);
        self
    }
    /// Attach an image to the result; the agent loop sends it to the
    /// model with the next call (and charges the image-token estimate
    /// to the context budget).
    pub fn with_image(mut self, data: impl Into<String>, media_type: impl Into<String>) -> Self {
        self.image = Some(ImageAttachment::new(data, media_type));
        self
    }
}

/// What the gate needs to know about a call before it runs.
#[derive(Clone, Debug, Default)]
pub struct PlannedAction {
    /// Class of this particular call when it differs from [`Tool::class`]
    /// (a browser click can be a navigation, a submission or a payment).
    pub class: Option<ActionClass>,
    pub summary: String,
    pub recipients: Vec<String>,
    pub labels: Vec<DataLabel>,
}

pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    fn class(&self) -> ActionClass;

    fn name(&self) -> String {
        self.spec().name
    }

    /// Describe the effect for the gatekeeper.
    ///
    /// Also where a tool sends back arguments it cannot accept: nothing has
    /// run yet, so an [`Error::Invalid`] here tells the turn loop the work is
    /// still open. Name the argument, what is wrong with it and what would be
    /// accepted. The same error from [`Tool::call`] comes too late for that:
    /// a write that already started may have changed something.
    fn plan(&self, _args: &Value, _ctx: &ToolContext) -> Result<PlannedAction> {
        Ok(PlannedAction { summary: self.name(), ..Default::default() })
    }

    /// Run immediately. Only called after the gate allowed it.
    fn call(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput>;

    /// Deferred form: an approval whose stored payload an executor will run.
    /// Tools with external effects implement this instead of `call`.
    fn to_approval(&self, _args: &Value, _ctx: &ToolContext) -> Result<Option<NewApproval>> {
        Ok(None)
    }

    /// The identity standing grants bind this tool's version under.
    /// Defaults to the registry name; third-party tools use their
    /// structured identity instead (registry names can collide across
    /// servers, so they never carry a security decision).
    fn subject(&self) -> String {
        hatch_policy::tool_subject(&self.name())
    }

    /// What its author says it does, in full, for checks that read it.
    /// Tools whose spec shortens or wraps that override it.
    fn description(&self) -> String {
        self.spec().description
    }

    /// Version of this tool's definition, which standing grants bind to.
    /// Defaults to the digest of the model-facing spec; tools whose real
    /// definition lives elsewhere (third-party servers) override it with
    /// the digest of the full original definition.
    fn version(&self) -> String {
        let spec = serde_json::to_value(self.spec()).unwrap_or(Value::Null);
        hatch_core::digest::version_digest("hatch.tool", &spec)
    }
}

/// Ordered set of tools offered to the model.
#[derive(Default, Clone)]
pub struct Registry {
    tools: Vec<Arc<dyn Tool>>,
    pub(crate) skill_registry: Option<Arc<hatch_skills::SkillRegistry>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, t: Arc<dyn Tool>) -> Self {
        self.register(t);
        self
    }

    pub fn register(&mut self, t: Arc<dyn Tool>) {
        self.tools.retain(|x| x.name() != t.name());
        self.tools.push(t);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.iter().find(|t| t.name() == name).cloned()
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|t| t.spec()).collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.iter().map(|t| t.name()).collect()
    }

    pub fn skill_registry(&self) -> Option<&hatch_skills::SkillRegistry> {
        self.skill_registry.as_deref()
    }

    /// A registry without the tools `policy` forbids: what may be shown to
    /// a model or a client, who then neither sees nor finds them.
    pub fn permitted(&self, policy: &PolicyConfig) -> Registry {
        Registry {
            tools: self.tools.iter().filter(|t| !policy.forbids(&t.subject())).cloned().collect(),
            skill_registry: self.skill_registry.clone(),
        }
    }

    /// A registry with only the named tools (order preserved). Used to give a
    /// sub-agent a narrowed tool set; it can never add tools.
    pub fn filtered(&self, names: &[&str]) -> Registry {
        Registry {
            tools: self.tools.iter().filter(|t| names.contains(&t.name().as_str())).cloned().collect(),
            skill_registry: self.skill_registry.clone().filter(|_| names.contains(&"load_skill")),
        }
    }
}

/// Typed argument helpers.
pub fn arg_str<'v>(args: &'v Value, key: &str) -> Result<&'v str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| Error::Invalid(format!("missing string argument `{key}`")))
}

pub fn arg_opt_str<'v>(args: &'v Value, key: &str) -> Option<&'v str> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

pub fn arg_u64(args: &Value, key: &str, default: u64) -> u64 {
    args.get(key).and_then(Value::as_u64).unwrap_or(default)
}

pub fn arg_str_list(args: &Value, key: &str) -> Vec<String> {
    match args.get(key) {
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        Some(Value::String(s)) => s.split([',', ';', '，']).map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
        _ => vec![],
    }
}
