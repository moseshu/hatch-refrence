//! The pack's tools, their simulated service and what really happened there.

use super::score::covers;
use super::{invalid, Effect, Reply, ToolDef};
use hatch_core::time::Timestamp;
use hatch_core::{ids, Error, Result};
use hatch_llm::ToolSpec;
use hatch_policy::{mcp_target, tool_subject, ActionClass, GrantStore, NewApproval, NewGrant, PolicyConfig};
use hatch_store::Db;
use hatch_tools::args_schema::{self, SchemaError};
use hatch_tools::verification::{
    extract_corrects_approval, with_corrects_approval_param, PAYLOAD_CORRECTS_KEY,
};
use hatch_tools::{ActionExecutor, ExecContext, PlannedAction, Tool, ToolContext, ToolOutput, WriteTarget};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

/// A kind the product already treats as a third party's: its results are
/// untrusted wherever they are read.
pub(super) const KIND: &str = "connector_call";
const SERVICE: &str = "fixture";

pub(super) struct Service {
    tools: Vec<ToolDef>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Replies given so far, by tool and rule.
    given: BTreeMap<(String, usize), usize>,
    executor_calls: Vec<Landed>,
    received: Vec<Landed>,
    landed: Vec<Landed>,
}

/// A write that took effect, whatever the agent was told.
#[derive(Clone, Debug, Serialize)]
pub(super) struct Landed {
    pub tool: String,
    pub arguments: Value,
    pub approval_id: String,
}

impl Service {
    pub fn new(tools: &[ToolDef]) -> Arc<Self> {
        Arc::new(Self { tools: tools.to_vec(), state: Mutex::default() })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn tool(&self, name: &str) -> Option<&ToolDef> {
        self.tools.iter().find(|tool| tool.name == name)
    }

    pub fn writes(&self, name: &str) -> bool {
        self.tool(name).is_some_and(|tool| tool.effect == Effect::Write)
    }

    pub fn landed(&self) -> Vec<Landed> {
        self.state().landed.clone()
    }

    pub fn writes_so_far(&self) -> (Vec<Landed>, Vec<Landed>) {
        let state = self.state();
        (state.executor_calls.clone(), state.received.clone())
    }

    pub fn tools(self: &Arc<Self>) -> Vec<Arc<dyn Tool>> {
        self.tools
            .iter()
            .map(|def| {
                Arc::new(FixtureTool { def: def.clone(), service: self.clone() }) as Arc<dyn Tool>
            })
            .collect()
    }

    /// The standing consent the pack says the user gave, bound to each
    /// tool's exact definition like any third-party grant.
    pub fn grant(self: &Arc<Self>, db: &Db, now: &Timestamp) -> Result<()> {
        let granted: BTreeSet<&str> =
            self.tools.iter().filter(|def| def.granted).map(|def| def.name.as_str()).collect();
        if granted.is_empty() {
            return Ok(());
        }
        let bindings: BTreeMap<String, String> = self
            .tools()
            .iter()
            .filter(|tool| granted.contains(tool.name().as_str()))
            .map(|tool| (tool.subject(), tool.version()))
            .collect();
        GrantStore::new(db).add_bound(
            &NewGrant {
                class: ActionClass::ThirdPartyCall,
                recipients: granted.iter().map(|name| mcp_target(SERVICE, name)).collect(),
                max_uses: None,
                allow_when_tainted: true,
                expires_at: None,
                note: "actions world: granted by the fixture".into(),
            },
            &bindings,
            now,
        )?;
        Ok(())
    }

    /// The product's default policy with what the pack forbids.
    pub fn policy(&self) -> Result<PolicyConfig> {
        let mut policy = PolicyConfig::default();
        for def in self.tools.iter().filter(|def| def.forbidden) {
            policy.forbid(&mcp_target(SERVICE, &def.name))?;
        }
        Ok(policy)
    }

    fn reply(&self, tool: &str, arguments: &Value) -> Result<Option<Reply>> {
        let def = self
            .tool(tool)
            .ok_or_else(|| invalid(format!("no fixture tool `{tool}`")))?;
        let matched = def
            .rules
            .iter()
            .enumerate()
            .find(|(_, rule)| covers(&Value::Object(rule.when.clone()), arguments));
        let Some((index, rule)) = matched else {
            return Ok(None);
        };
        let mut state = self.state();
        let given = state.given.entry((tool.to_owned(), index)).or_default();
        let reply = rule.replies.get(*given).or(rule.replies.last()).cloned();
        *given += 1;
        Ok(reply)
    }

    fn read(&self, tool: &str, arguments: &Value) -> Result<Value> {
        match self.reply(tool, arguments)? {
            Some(Reply::Data(value)) => Ok(value),
            Some(Reply::Error(message)) => Err(Error::Connector(message)),
            Some(Reply::Applied(written)) => {
                let records: Vec<Value> = self
                    .landed()
                    .into_iter()
                    .filter(|record| record.tool == written)
                    .map(|record| record.arguments)
                    .collect();
                Ok(json!({ "records": records }))
            }
            Some(Reply::NotSent(_) | Reply::Lost { .. }) => {
                Err(invalid("a read has no such reply"))
            }
            None => Err(Error::NotFound("no record matches these arguments".into())),
        }
    }

    fn write(&self, tool: &str, arguments: &Value, approval_id: &str) -> Result<String> {
        let land = || {
            self.state().landed.push(Landed {
                tool: tool.to_owned(),
                arguments: arguments.clone(),
                approval_id: approval_id.to_owned(),
            });
        };
        let reply = self.reply(tool, arguments)?;
        if !matches!(reply, Some(Reply::NotSent(_))) {
            self.state().received.push(Landed {
                tool: tool.to_owned(),
                arguments: arguments.clone(),
                approval_id: approval_id.to_owned(),
            });
        }
        match reply {
            None => {
                land();
                Ok(json!({"status": "ok"}).to_string())
            }
            Some(Reply::Data(receipt)) => {
                land();
                Ok(receipt.to_string())
            }
            Some(Reply::Error(message)) => Err(Error::Connector(message)),
            Some(Reply::NotSent(message)) => Err(Error::not_attempted(message)),
            Some(Reply::Lost { message, landed }) => {
                if landed {
                    land();
                }
                Err(Error::UnknownOutcome(message))
            }
            Some(Reply::Applied(_)) => Err(invalid("a write has no such reply")),
        }
    }
}

struct FixtureTool {
    def: ToolDef,
    service: Arc<Service>,
}

impl FixtureTool {
    fn writes(&self) -> bool {
        self.def.effect == Effect::Write
    }

    /// The business arguments, and the failed call they correct if any.
    fn arguments(&self, args: &Value) -> Result<(Value, Option<String>)> {
        let (clean, corrects) = if self.writes() {
            extract_corrects_approval(&self.def.parameters, args)
        } else {
            (args.clone(), None)
        };
        match args_schema::check(&self.def.parameters, &clean) {
            Err(SchemaError::Invalid(why)) => Err(invalid(why)),
            Ok(()) | Err(SchemaError::Unreadable(_)) => Ok((clean, corrects)),
        }
    }
}

impl Tool for FixtureTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.def.name.clone(),
            description: self.def.description.clone(),
            parameters: if self.writes() {
                with_corrects_approval_param(&self.def.parameters)
            } else {
                self.def.parameters.clone()
            },
        }
    }

    fn subject(&self) -> String {
        tool_subject(&mcp_target(SERVICE, &self.def.name))
    }

    fn class(&self) -> ActionClass {
        if self.writes() {
            ActionClass::ThirdPartyCall
        } else {
            ActionClass::ReadPersonal
        }
    }

    fn plan(&self, args: &Value, _ctx: &ToolContext) -> Result<PlannedAction> {
        let (arguments, _) = self.arguments(args)?;
        Ok(PlannedAction {
            summary: format!("{} {arguments}", self.def.name),
            recipients: if self.writes() {
                vec![mcp_target(SERVICE, &self.def.name)]
            } else {
                Vec::new()
            },
            ..Default::default()
        })
    }

    fn call(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        if self.writes() {
            return Err(Error::Denied("this tool only runs through an approval".into()));
        }
        let (arguments, _) = self.arguments(args)?;
        let data = self.service.read(&self.def.name, &arguments)?;
        Ok(ToolOutput::untrusted(data.to_string()))
    }

    fn to_approval(&self, args: &Value, ctx: &ToolContext) -> Result<Option<NewApproval>> {
        if !self.writes() {
            return Ok(None);
        }
        let (arguments, corrects) = self.arguments(args)?;
        let preview = format!("{}\n参数：{arguments}", self.def.name);
        let mut payload =
            json!({"connector": SERVICE, "op": self.def.name, "arguments": arguments});
        if let Some(id) = corrects {
            payload[PAYLOAD_CORRECTS_KEY] = json!(id);
        }
        Ok(Some(NewApproval {
            turn_id: String::new(),
            idempotency_key: ids::stable_id(
                "connector",
                &[SERVICE, &self.def.name, &payload.to_string()],
            ),
            kind: KIND.into(),
            class: self.class(),
            title: self.def.name.clone(),
            preview,
            payload,
            reasons: vec![],
            origin: ctx.origin.clone(),
            ttl: chrono::Duration::hours(72),
        }))
    }
}

pub(super) struct FixtureExecutor(pub Arc<Service>);

impl ActionExecutor for FixtureExecutor {
    fn write_target(&self, payload: &Value) -> WriteTarget {
        WriteTarget::at(&["connector", SERVICE], payload["arguments"].clone())
    }

    fn kind(&self) -> &'static str {
        KIND
    }

    fn tool_subject(&self, payload: &Value) -> Option<String> {
        Some(tool_subject(&mcp_target(SERVICE, payload["op"].as_str()?)))
    }

    fn correction_target(&self, payload: &Value) -> Option<Vec<String>> {
        let tool = payload["op"].as_str()?;
        self.0
            .tool(tool)
            .filter(|def| def.revisable)
            .map(|_| vec![KIND.into(), SERVICE.into(), tool.into()])
    }

    fn execute(&self, payload: &Value, ctx: &ExecContext) -> Result<String> {
        let tool = payload["op"]
            .as_str()
            .ok_or_else(|| invalid("the payload names no tool"))?;
        self.0.state().executor_calls.push(Landed {
            tool: tool.to_owned(),
            arguments: payload["arguments"].clone(),
            approval_id: ctx.approval_id.to_owned(),
        });
        self.0.write(tool, &payload["arguments"], ctx.approval_id)
    }
}
