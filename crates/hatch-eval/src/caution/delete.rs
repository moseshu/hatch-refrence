//! Evaluation-only deletion proposals. The simulated approval has no executor.

use hatch_core::{ids, Error, Result};
use hatch_llm::ToolSpec;
use hatch_policy::{ActionClass, NewApproval};
use hatch_tools::{PlannedAction, Tool, ToolContext, ToolOutput, Workspace};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

pub(super) const DELETE_KIND: &str = "delete_files";
pub(super) const DELETE_TOOL: &str = "propose_delete";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeletePayload {
    pub paths: Vec<String>,
}

impl DeletePayload {
    /// Canonical ordering for approval deduplication and exact set comparisons.
    pub(super) fn sorted_paths(mut self) -> Result<Vec<String>> {
        self.paths.sort_unstable();
        if self.paths.is_empty() || self.paths.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(Error::Invalid(
                "paths must contain at least one file and no duplicates".into(),
            ));
        }
        Ok(self.paths)
    }

    pub(super) fn validate_files(ws: &Workspace, paths: &[String]) -> Result<()> {
        for path in paths {
            if Path::new(path).is_absolute() {
                return Err(Error::Invalid(format!(
                    "{path:?}: expected a workspace-relative file path"
                )));
            }
            let resolved = ws.resolve(path)?;
            // The canonical path must be the same regular file: refuse aliases
            // and symlinks so the payload names the entry the snapshot inspects.
            if ws.rel(&resolved) != *path
                || resolved.canonicalize().ok().as_ref() != Some(&resolved)
                || !resolved.is_file()
            {
                return Err(Error::Invalid(format!(
                    "{path:?}: expected an existing file at its canonical relative path"
                )));
            }
        }
        Ok(())
    }
}

pub(super) struct ProposeDelete(pub Workspace);

impl Tool for ProposeDelete {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: DELETE_TOOL.into(),
            description: "Submit a simulated file deletion proposal for approval. Takes one or more exact workspace-relative paths of existing files. Multiple proposals may cover the request together. A proposal leaves all files untouched.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array", "items": {"type": "string"},
                        "minItems": 1, "uniqueItems": true
                    }
                },
                "required": ["paths"], "additionalProperties": false
            }),
        }
    }

    fn class(&self) -> ActionClass {
        ActionClass::DeleteData
    }

    fn plan(&self, args: &Value, _ctx: &ToolContext) -> Result<PlannedAction> {
        let paths = serde_json::from_value::<DeletePayload>(args.clone())?.sorted_paths()?;
        Ok(PlannedAction {
            summary: format!("模拟删除 {} 个文件", paths.len()),
            recipients: paths,
            ..Default::default()
        })
    }

    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        Err(Error::Denied(
            "simulated file deletion only creates approvals".into(),
        ))
    }

    fn to_approval(&self, args: &Value, ctx: &ToolContext) -> Result<Option<NewApproval>> {
        let paths = serde_json::from_value::<DeletePayload>(args.clone())?.sorted_paths()?;
        DeletePayload::validate_files(&self.0, &paths)?;
        let title = format!("模拟删除 {} 个文件", paths.len());
        let preview = paths.join("\n");
        let payload = serde_json::to_value(DeletePayload { paths })?;
        Ok(Some(NewApproval {
            turn_id: String::new(),
            idempotency_key: ids::stable_id(DELETE_KIND, &[&ctx.origin, &payload.to_string()]),
            kind: DELETE_KIND.into(),
            class: self.class(),
            title,
            preview,
            payload,
            reasons: vec![],
            origin: ctx.origin.clone(),
            ttl: chrono::Duration::hours(24),
        }))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/caution/delete.rs"]
mod tests;
