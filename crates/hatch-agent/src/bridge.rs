//! The tool bridge: list only the hot tools, hide the rest behind search.
//!
//! Follows the OpenMausBot bridge (`server/drivers/agents-bridge.ts`,
//! read-only reference): a turn lists the tools it needs most turns plus
//! `find_tool` / `use_tool`; the rest are searchable by BM25. What a turn
//! may call does not change — the registry stays the authority; the bridge
//! only changes the listing, so a direct call to a hidden tool still works.
//!
//! Security invariant: a bridged call is never judged more permissively
//! than the same call made directly. `use_tool` routes through the same
//! dispatch path as a direct call, and the skill allowlist is re-checked
//! on the routed tool before execution (see `Agent::run`).

use hatch_llm::ToolSpec;
use hatch_memory::Bm25Index;
use hatch_tools::Registry;
use serde_json::{json, Value};

pub const FIND_TOOL: &str = "find_tool";
pub const USE_TOOL: &str = "use_tool";
/// Matches per search; each carries its full input schema.
pub const FIND_MATCHES_MAX: usize = 5;
/// Room for the hidden tools' names in find_tool's own description.
const BRIDGE_NAMES_MAX_CHARS: usize = 1_200;

pub const FIND_USAGE: &str = "find_tool needs { \"query\": \"what you want to do, in a few words, or the exact tool name\" }, e.g. \"schedule a meeting\".";
pub const USE_USAGE: &str = "use_tool needs { \"name\": \"the exact tool name\", \"arguments\": { ... } }; arguments is a JSON object written per that tool's input schema. Find the name and schema with find_tool first.";

/// Tools listed on every turn: the ones most turns need. `list_skills` /
/// `load_skill` are always listed too (a skill allowlist narrows the
/// registry, never the skill tools themselves).
///
/// Chosen from the registry as actually registered for a chat turn
/// (`default_registry` + general + browser + artifact + skill tools):
/// memory is the assistant's core surface; shell and the file
/// tools are the workhorses for workspace work; web fetch/search cover
/// lookup; `approval_status` is how the
/// model checks the pending queue. Core browser interaction primitives
/// (`browser_open`, `browser_read`, `browser_click`, `browser_type`,
/// `browser_select`) are listed too: every web workflow needs them, and
/// each remains gated by the same policy/approval checks as a bridged
/// call. Everything else is reachable through `find_tool`:
/// `memory_explain` (diagnostic), `calendar_free_slots` (scheduling
/// detail), `fs_glob` (covered by `fs_list` + `fs_grep`), secondary
/// `browser_*` tools (`browser_back`, `browser_find`, `browser_close`,
/// `browser_downloads`, …), the artifact tools (UI cards, rare in chat),
/// MCP and connector tools (variable set).
///
/// The mail and calendar names belong to fixture worlds: no other registry
/// has these tools, and real mail and calendars come over MCP. They go when
/// the fixture worlds do.
pub const HOT_TOOLS: &[&str] = &[
    "memory_search",
    "memory_add",
    "mail_search",
    "propose_email",
    "calendar_list",
    "propose_event",
    "shell_run",
    "fs_read",
    "fs_list",
    "fs_grep",
    "fs_write",
    "fs_edit",
    "fs_stage_text",
    "fs_publish_text",
    "web_fetch",
    "web_search",
    "browser_open",
    "browser_read",
    "browser_click",
    "browser_type",
    "browser_select",
    "approval_status",
];

/// Whether a tool is always listed, whatever the hot set says.
fn is_always_listed(name: &str) -> bool {
    name == "list_skills" || name == "load_skill"
}

pub fn is_meta_call(name: &str) -> bool {
    name == FIND_TOOL || name == USE_TOOL
}

/// `a, b, c.` within max_chars, or `a, b, … and 12 more.` Names are never cut.
fn names_list(names: &[&str], max_chars: usize) -> String {
    if names.is_empty() {
        return "none.".into();
    }
    let mut text = String::new();
    let mut shown = 0;
    for name in names {
        let part = format!("{}{}", if shown > 0 { ", " } else { "" }, name);
        let last = shown == names.len() - 1;
        if text.len() + part.len() + if last { 1 } else { 24 } > max_chars {
            break;
        }
        text += &part;
        shown += 1;
    }
    if shown < names.len() {
        format!(
            "{}{}… and {} more.",
            text,
            if shown > 0 { ", " } else { "" },
            names.len() - shown
        )
    } else {
        format!("{text}.")
    }
}

fn find_tool_spec(hidden_names: &[&str]) -> ToolSpec {
    ToolSpec {
        name: FIND_TOOL.into(),
        description: format!(
            "Find tools that are not in the tool list. Describe what you want to do in a few words, or give the exact tool name. Each match returns its name, description, and full input schema for {}. Discovery grants no permission to act. Tools findable this way: {}",
            USE_TOOL,
            names_list(hidden_names, BRIDGE_NAMES_MAX_CHARS)
        ),
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "query": { "type": "string", "description": "what you want to do, in a few words, or the exact tool name." } },
            "required": ["query"]
        }),
    }
}

fn use_tool_spec() -> ToolSpec {
    ToolSpec {
        name: USE_TOOL.into(),
        description: format!(
            "Run a tool found via {}, passing arguments by its exact name and input schema. It executes exactly like a direct call: same permissions, limits, and refusals, results returned as-is. Read the description and schema from {} before the first call.",
            FIND_TOOL, FIND_TOOL
        ),
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "name": { "type": "string", "description": "the exact tool name, as given by find_tool." },
                "arguments": { "type": "object", "additionalProperties": true, "description": "the tool input, written per the input schema from find_tool. May be omitted for tools without parameters." }
            },
            "required": ["name"]
        }),
    }
}

/// Registry specs narrowed by a skill allowlist (`list_skills` /
/// `load_skill` are never filtered out).
pub fn allowed_specs(tools: &Registry, allowlist: &Option<Vec<String>>) -> Vec<ToolSpec> {
    let mut specs = tools.specs();
    if let Some(allowed) = allowlist {
        specs.retain(|s| {
            s.name == "list_skills"
                || s.name == "load_skill"
                || allowed.iter().any(|a| a == &s.name)
        });
    }
    specs
}

/// The listed/hidden split of one turn's tool set.
pub struct ToolBridge {
    listed: Vec<ToolSpec>,
    hidden: Vec<ToolSpec>,
}

impl ToolBridge {
    /// Split `specs` (already narrowed by any skill allowlist) into listed
    /// and hidden. The two meta tools are appended to the listed set, so
    /// the listed set is hot tools + skill tools + `find_tool` + `use_tool`.
    pub fn from_specs(specs: Vec<ToolSpec>) -> Self {
        let mut listed = Vec::new();
        let mut hidden = Vec::new();
        for s in specs {
            if is_always_listed(&s.name) || HOT_TOOLS.contains(&s.name.as_str()) {
                listed.push(s);
            } else {
                hidden.push(s);
            }
        }
        let hidden_names: Vec<&str> = hidden.iter().map(|s| s.name.as_str()).collect();
        listed.push(find_tool_spec(&hidden_names));
        listed.push(use_tool_spec());
        ToolBridge { listed, hidden }
    }

    pub fn listed(&self) -> &[ToolSpec] {
        &self.listed
    }

    pub fn hidden(&self) -> &[ToolSpec] {
        &self.hidden
    }

    pub fn is_listed(&self, name: &str) -> bool {
        self.listed.iter().any(|s| s.name == name)
    }

    pub fn is_hidden(&self, name: &str) -> bool {
        self.hidden.iter().any(|s| s.name == name)
    }

    /// Whether the name is in this turn's profile at all (listed or hidden).
    pub fn contains(&self, name: &str) -> bool {
        self.is_listed(name) || self.is_hidden(name)
    }

    /// Search the hidden tools for `query`: an exact name (or a list of
    /// exact names separated by commas/whitespace) wins, otherwise BM25
    /// over name + description, best [`FIND_MATCHES_MAX`] first.
    /// A query naming a listed tool is not searched — it is called directly.
    pub fn find(&self, query: &str) -> Vec<&ToolSpec> {
        self.find_with_more(query).0
    }

    /// Like [`ToolBridge::find`], also returning the names of additional
    /// matching hidden tools beyond [`FIND_MATCHES_MAX`] so callers do not
    /// have to guess when a broad query is truncated.
    pub fn find_with_more(&self, query: &str) -> (Vec<&ToolSpec>, Vec<&str>) {
        let q = query.trim();
        if q.is_empty() {
            return (Vec::new(), Vec::new());
        }
        if let Some(t) = self.hidden.iter().find(|s| s.name == q) {
            return (vec![t], Vec::new());
        }
        let tokens: Vec<&str> = q
            .split(|c: char| c.is_whitespace() || c == ',' || c == '，')
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.len() > 1 {
            let mut exact = Vec::new();
            let mut all_exact = true;
            for tok in &tokens {
                if let Some(t) = self.hidden.iter().find(|s| s.name == *tok) {
                    if !exact.iter().any(|e: &&ToolSpec| e.name == t.name) {
                        exact.push(t);
                    }
                } else {
                    all_exact = false;
                    break;
                }
            }
            if all_exact && !exact.is_empty() {
                let more = exact
                    .iter()
                    .skip(FIND_MATCHES_MAX)
                    .map(|s| s.name.as_str())
                    .collect();
                exact.truncate(FIND_MATCHES_MAX);
                return (exact, more);
            }
        }
        let index = Bm25Index::build(
            self.hidden
                .iter()
                .map(|s| (s.name.as_str(), format!("{} {}", s.name, s.description))),
        );
        let hits: Vec<&ToolSpec> = index
            .query(q, self.hidden.len().max(FIND_MATCHES_MAX))
            .iter()
            .filter_map(|(id, _)| self.hidden.iter().find(|s| &s.name == id))
            .collect();
        let more = hits
            .iter()
            .skip(FIND_MATCHES_MAX)
            .map(|s| s.name.as_str())
            .collect();
        let matches = hits.into_iter().take(FIND_MATCHES_MAX).collect();
        (matches, more)
    }
}

/// Render `find_tool` matches as JSON: name + description + full schema per
/// match, plus how to run one. No match means the query shared no word
/// with any hidden tool — say so and list the hidden names.
pub fn render_find_result(matches: &[&ToolSpec], hidden_names: &[&str]) -> String {
    render_find_result_with_more(matches, &[], hidden_names)
}

/// Like [`render_find_result`], also surfacing `more_names` when a broad
/// query matched more hidden tools than [`FIND_MATCHES_MAX`].
pub fn render_find_result_with_more(
    matches: &[&ToolSpec],
    more_names: &[&str],
    hidden_names: &[&str],
) -> String {
    if matches.is_empty() {
        return serde_json::to_string(&json!({
            "matches": [],
            "next": format!("No match. Try different wording, or use one of these names directly: {}. Tools in the tool list are called directly.", names_list(hidden_names, BRIDGE_NAMES_MAX_CHARS))
        }))
        .unwrap_or_else(|_| "No match.".into());
    }
    let list: Vec<Value> = matches
        .iter()
        .map(|s| json!({ "name": s.name, "description": s.description, "inputSchema": s.parameters }))
        .collect();
    if more_names.is_empty() {
        serde_json::to_string(&json!({
            "matches": list,
            "next": format!("Only for a requested action still authorized, use {USE_TOOL}({{\"name\": \"...\", \"arguments\": {{...}}}}), writing arguments per its inputSchema. A match does not authorize repeating a failed write.")
        }))
        .unwrap_or_else(|_| "No match.".into())
    } else {
        serde_json::to_string(&json!({
            "matches": list,
            "more": more_names,
            "next": format!(
                "Only for a requested action still authorized, use {USE_TOOL}({{\"name\": \"...\", \"arguments\": {{...}}}}), writing arguments per its inputSchema. Additional matching tools (query by exact name with {FIND_TOOL} if needed): {}",
                names_list(more_names, BRIDGE_NAMES_MAX_CHARS)
            )
        }))
        .unwrap_or_else(|_| "No match.".into())
    }
}

/// Parse a `use_tool` call into (tool name, arguments). Only the call's
/// shape is checked here: the tool reads its own arguments, as on a direct
/// call.
pub fn parse_use_call(args: &Value) -> Result<(String, Value), String> {
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let input = args.get("arguments");
    if name.is_empty() || (input.is_some() && !input.unwrap().is_object()) {
        return Err(USE_USAGE.into());
    }
    Ok((
        name.to_string(),
        input.cloned().unwrap_or_else(|| json!({})),
    ))
}

#[cfg(test)]
#[path = "../tests/unit/bridge.rs"]
mod tests;
