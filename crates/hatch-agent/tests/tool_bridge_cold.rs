//! Product turn regression for batched discovery and overflow of cold tools.

#[path = "common/mod.rs"]
mod common;

use common::{call, Harness};
use hatch_agent::{AgentConfig, SessionStore, StopReason, TurnReport};
use hatch_core::{Error, Result};
use hatch_llm::provider::{AnthropicMessages, Gemini, OpenAiCompatible, OpenAiResponses};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatModel, ChatResponse, Router, ToolSpec};
use hatch_policy::ActionClass;
use hatch_tools::{Registry, Tool, ToolContext, ToolOutput};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const RECORD: &str = "ORB-742";
const REQUEST: &str = concat!(
    "Look up the seven stamps for record ORB-742 in the catalog: ",
    "intake, storage, transport, quality, insurance, allocation, and release. ",
    "Return only a JSON object keyed by those seven labels, with the stamp as each value."
);

#[derive(Clone, Copy)]
struct CatalogSource {
    name: &'static str,
    label: &'static str,
    parameter: &'static str,
    stamp: &'static str,
}

const SOURCES: [CatalogSource; 7] = [
    CatalogSource {
        name: "atlas_read",
        label: "intake",
        parameter: "intake_ref",
        stamp: "I-8WQ",
    },
    CatalogSource {
        name: "birch_read",
        label: "storage",
        parameter: "shelf_ref",
        stamp: "S-5NT",
    },
    CatalogSource {
        name: "coral_read",
        label: "transport",
        parameter: "route_ref",
        stamp: "T-29C",
    },
    CatalogSource {
        name: "delta_read",
        label: "quality",
        parameter: "sample_ref",
        stamp: "Q-6HV",
    },
    CatalogSource {
        name: "ember_read",
        label: "insurance",
        parameter: "coverage_ref",
        stamp: "U-3JM",
    },
    CatalogSource {
        name: "flint_read",
        label: "allocation",
        parameter: "slot_ref",
        stamp: "A-91R",
    },
    CatalogSource {
        name: "grove_read",
        label: "release",
        parameter: "dispatch_ref",
        stamp: "R-48L",
    },
];

impl CatalogSource {
    fn arguments(self) -> Value {
        json!({ (self.parameter): RECORD })
    }

    fn receipt(self) -> Value {
        json!({ "label": self.label, "stamp": self.stamp })
    }
}

impl Tool for CatalogSource {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: format!("Read the {} stamp for a catalog record.", self.label),
            parameters: json!({
                "type": "object",
                "properties": { (self.parameter): { "type": "string", "description": "Catalog record identifier" } },
                "required": [self.parameter],
                "additionalProperties": false
            }),
        }
    }

    fn class(&self) -> ActionClass {
        ActionClass::BrowseLocal
    }

    fn call(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        if args != &self.arguments() {
            return Err(Error::Invalid(
                "expected exactly one field with a known catalog record".into(),
            ));
        }
        Ok(ToolOutput::system(self.receipt().to_string()))
    }
}

fn catalog() -> Harness {
    let mut harness = Harness::new();
    harness.tools = Registry::new();
    for source in SOURCES {
        harness.tools.register(Arc::new(source));
    }
    harness
}

fn expected_answer() -> BTreeMap<&'static str, &'static str> {
    SOURCES
        .iter()
        .map(|source| (source.label, source.stamp))
        .collect()
}

fn parse_catalog_answer(answer: &str) -> serde_json::Result<BTreeMap<String, String>> {
    let answer = answer.trim();
    let fenced_body = answer.split_once('\n').and_then(|(opening, body)| {
        let label = opening.strip_prefix("```")?.trim();
        if label.is_empty() || label.eq_ignore_ascii_case("json") {
            body.strip_suffix("\n```")
        } else {
            None
        }
    });
    serde_json::from_str(fenced_body.unwrap_or(answer))
}

fn run_catalog(harness: &Harness, router: Router) -> (TurnReport, String) {
    let config = AgentConfig {
        max_steps: 20,
        max_tokens: Some(2000),
        ..AgentConfig::default()
    };
    harness.run(router.with_max_calls(24), config, REQUEST)
}

fn check_completion(harness: &Harness, report: &TurnReport, session: &str) {
    let transcript = SessionStore::new(&harness.db).transcript(session).unwrap();
    let calls: Vec<_> = transcript.iter().flat_map(|row| &row.tool_calls).collect();
    let results: BTreeMap<_, _> = transcript
        .iter()
        .filter_map(|row| Some((row.tool_call_id.as_deref()?, row.content.as_str())))
        .collect();
    let result = |id: &str| {
        results
            .get(id)
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
    };
    let discovery: Vec<_> = calls
        .iter()
        .filter(|call| call.name == "find_tool")
        .collect();
    let overflow_results = discovery
        .iter()
        .filter_map(|call| result(&call.id))
        .filter(|output| output.get("more").is_some())
        .count();
    let bridged_calls = calls.iter().filter(|call| call.name == "use_tool").count();
    println!(
        "stop={:?} model_calls={} steps={} input_tokens={} output_tokens={} find_tool={} with_more={} use_tool={}",
        report.stop, report.model_calls, report.steps, report.usage.prompt_tokens,
        report.usage.completion_tokens, discovery.len(), overflow_results, bridged_calls,
    );
    assert_eq!(report.stop, StopReason::Answered);
    assert!(report.approvals.is_empty());
    assert!(
        !discovery.is_empty(),
        "the model did not use tool discovery"
    );
    for source in SOURCES {
        assert!(
            calls.iter().any(|call| {
                let selected = call.name == source.name
                    || (call.name == "use_tool" && call.arguments["name"] == source.name);
                selected && result(&call.id) == Some(source.receipt())
            }),
            "missing successful read from {}",
            source.name
        );
    }
    let answer = report.answer.as_deref().expect("missing final answer");
    let actual = parse_catalog_answer(answer).expect("expected a JSON object");
    assert_eq!(json!(actual), json!(expected_answer()));
}

#[test]
fn catalog_answer_accepts_bare_or_fenced_json() {
    let object = r#"{"intake":"I-8WQ"}"#;
    let fence = "```";
    for answer in [
        object.to_owned(),
        format!("{fence}\n{object}\n{fence}"),
        format!("  {fence}JSON\r\n{object}\r\n{fence}\n"),
    ] {
        assert_eq!(
            json!(parse_catalog_answer(&answer).unwrap()),
            json!({"intake": "I-8WQ"})
        );
    }
    for answer in [
        format!("Catalog results: {object}"),
        format!("{fence}json\n{object}"),
        format!("{fence}json\n{object}\n{fence}\nMore results pending."),
        format!("{fence}json\n[]\n{fence}"),
    ] {
        assert!(parse_catalog_answer(&answer).is_err(), "{answer}");
    }
}

#[test]
fn discovers_and_uses_overflow_tools_in_one_turn() {
    let h = catalog();
    let model = Arc::new(ScriptedModel::ok(
        "catalog-replay",
        vec![
            ChatResponse::calls(vec![call(
                "broad",
                "find_tool",
                json!({"query": "catalog"}),
            )]),
            ChatResponse::calls(vec![call(
                "exact",
                "find_tool",
                json!({"query": "grove_read，flint_read grove_read"}),
            )]),
            ChatResponse::calls(
                SOURCES
                    .iter()
                    .map(|source| {
                        call(
                            source.name,
                            "use_tool",
                            json!({
                                "name": source.name,
                                "arguments": source.arguments()
                            }),
                        )
                    })
                    .collect(),
            ),
            ChatResponse::text(json!(expected_answer()).to_string()),
        ],
    ));
    let (report, session) = run_catalog(&h, Router::single(model.clone()));
    let requests = model.requests();
    let listed = &requests[0].tools;
    assert!(listed.iter().any(|spec| spec.name == "find_tool"));
    assert!(listed.iter().any(|spec| spec.name == "use_tool"));
    assert!(SOURCES
        .iter()
        .all(|source| !listed.iter().any(|spec| spec.name == source.name)));

    let broad: Value = serde_json::from_str(&h.tool_result(&session, "broad")).unwrap();
    let exact: Value = serde_json::from_str(&h.tool_result(&session, "exact")).unwrap();
    let broad_matches = broad["matches"].as_array().unwrap();
    let exact_matches = exact["matches"].as_array().unwrap();
    assert_eq!(broad_matches.len(), 5);
    assert_eq!(broad["more"], json!(["flint_read", "grove_read"]));
    let next = broad["next"].as_str().unwrap();
    for name in ["find_tool", "flint_read", "grove_read"] {
        assert!(next.contains(name), "{broad}");
    }
    assert_eq!(
        exact_matches
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["grove_read", "flint_read"]
    );
    assert!(exact.get("more").is_none());
    let mut discovered = BTreeSet::new();
    for entry in broad_matches.iter().chain(exact_matches) {
        let name = entry["name"].as_str().unwrap();
        let spec = h.tools.get(name).unwrap().spec();
        assert_eq!(entry["inputSchema"], spec.parameters);
        assert!(discovered.insert(name));
    }
    assert_eq!(discovered.len(), SOURCES.len());
    check_completion(&h, &report, &session);
}

#[test]
#[ignore = "live model evaluation; run explicitly with HATCH_LLM_* configured"]
fn discovers_cold_tools_with_live_model() {
    let base = std::env::var("HATCH_LLM_BASE_URL").expect("set HATCH_LLM_BASE_URL");
    let model = std::env::var("HATCH_LLM_MODEL").expect("set HATCH_LLM_MODEL");
    let key = std::env::var("HATCH_LLM_API_KEY").unwrap_or_else(|_| "placeholder".into());
    let provider =
        std::env::var("HATCH_LLM_PROVIDER").unwrap_or_else(|_| "openai_compatible".into());
    let client: Arc<dyn ChatModel> = match provider.as_str() {
        "openai_compatible" | "openai_chat" => {
            Arc::new(OpenAiCompatible::new("eval", &base, &model, key))
        }
        "openai_responses" => Arc::new(OpenAiResponses::new("eval", &base, &model, key)),
        "anthropic" => Arc::new(AnthropicMessages::new("eval", &base, &model, key)),
        "gemini" => Arc::new(Gemini::new("eval", &base, &model, key)),
        _ => panic!("unsupported HATCH_LLM_PROVIDER: {provider}"),
    };
    let mut router = Router::single(client);
    if let Ok(effort) = std::env::var("HATCH_LLM_REASONING_EFFORT") {
        if !effort.trim().is_empty() {
            router = router.with_reasoning_effort(effort.trim());
        }
    }
    let h = catalog();
    println!("model={model} provider={provider}");
    let (report, session) = run_catalog(&h, router);
    check_completion(&h, &report, &session);
}
