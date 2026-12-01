//! Stage bounded HTML parts inside the session database, then use the normal
//! workspace write approval for the assembled file.

use super::fs_write::{normalised_rel, FsWrite};
use crate::tool::{arg_str, PlannedAction, Tool, ToolContext, ToolOutput};
use crate::Workspace;
use hatch_core::{ids, Error, Result};
use hatch_llm::ToolSpec;
use hatch_policy::{ActionClass, NewApproval};
use hatch_store::{params, DbResultExt, OptionalExtension};
use regex::Regex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::OnceLock;

const MAX_PARTS: u64 = 32;
const MAX_PART_BYTES: usize = 16 * 1024;

pub(super) struct StageHtml {
    pub ws: Workspace,
}

pub(super) struct PublishHtml {
    pub ws: Workspace,
}

fn draft_key(ws: &Workspace, args: &Value, ctx: &ToolContext) -> Result<(String, String)> {
    let path = normalised_rel(ws, arg_str(args, "path")?)?;
    let draft = arg_str(args, "draft")?;
    if draft.is_empty()
        || draft.len() > 64
        || !draft
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(Error::Invalid(
            "draft must be 1–64 ASCII letters, digits, hyphens or underscores".into(),
        ));
    }
    if !Path::new(&path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html"))
    {
        return Err(Error::Invalid(
            "HTML drafts require a .html output path".into(),
        ));
    }
    let root = ws
        .root()
        .to_str()
        .ok_or_else(|| Error::Invalid("workspace root is not UTF-8".into()))?;
    Ok((ids::digest(&[&ctx.origin, root, &path, draft]), path))
}

impl Tool for StageHtml {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs_stage_html".into(),
            description: "Stage one part of a long HTML file privately for the current session. Prefer this over fs_write for long HTML. Choose a draft id and total first, then send one small part per call in document order. Repeat the same draft, path and part number to retry an identical part, or choose a new draft id to revise an existing part. Include the opening and closing HTML/body tags across the full draft. After all parts are saved, submit one fs_publish_html call. Staging creates no workspace file or approval.".into(),
            parameters: json!({"type": "object", "properties": {
                "path": {"type": "string", "description": "workspace output path ending in .html"},
                "draft": {"type": "string", "description": "stable draft id for this document"},
                "part": {"type": "integer", "minimum": 1, "maximum": MAX_PARTS},
                "total": {"type": "integer", "minimum": 1, "maximum": MAX_PARTS},
                "content": {"type": "string", "description": "one part, at most 16 KiB; keep each tool response comfortably below the model output limit"}
            }, "required": ["path", "draft", "part", "total", "content"]}),
        }
    }

    // Private session bookkeeping. Only PublishHtml changes a workspace file.
    fn class(&self) -> ActionClass {
        ActionClass::ReadPersonal
    }

    fn call(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let (key, path) = draft_key(&self.ws, args, ctx)?;
        let part = args["part"].as_u64().unwrap_or(0);
        let total = args["total"].as_u64().unwrap_or(0);
        if part == 0 || part > total || total > MAX_PARTS {
            return Err(Error::Invalid(format!(
                "expected 1 ≤ part ≤ total ≤ {MAX_PARTS}"
            )));
        }
        let content = arg_str(args, "content")?;
        if content.is_empty() || content.len() > MAX_PART_BYTES || content.contains('\0') {
            return Err(Error::Invalid(
                "each part must be nonempty text of at most 16 KiB".into(),
            ));
        }
        let saved = ctx.db.transaction(|conn| {
            let existing_total: Option<u64> = conn
                .query_row("SELECT total FROM html_draft_parts WHERE draft_key = ?1 LIMIT 1", [&key], |r| r.get(0))
                .optional().db()?;
            if existing_total.is_some_and(|old| old != total) {
                return Err(Error::Invalid("draft total differs from saved parts".into()));
            }
            let existing: Option<String> = conn
                .query_row("SELECT content FROM html_draft_parts WHERE draft_key = ?1 AND part = ?2", params![key, part], |r| r.get(0))
                .optional().db()?;
            if let Some(old) = existing {
                if old != content {
                    return Err(Error::Invalid("part already has different content; use a new draft id to revise it".into()));
                }
            } else {
                conn.execute(
                    "INSERT INTO html_draft_parts (draft_key, part, total, content) VALUES (?1, ?2, ?3, ?4)",
                    params![key, part, total, content],
                ).db()?;
            }
            let mut query = conn.prepare("SELECT part FROM html_draft_parts WHERE draft_key = ?1 ORDER BY part").db()?;
            let rows = query.query_map([&key], |row| row.get::<_, u64>(0)).db()?;
            rows.collect::<hatch_store::rusqlite::Result<Vec<_>>>().db()
        })?;
        Ok(ToolOutput::system(format!(
            "已暂存 {path} 第 {part}/{total} 段。已收到段号 {saved:?}。工作区文件尚未写入。"
        )))
    }
}

impl PublishHtml {
    fn write_args(&self, args: &Value, ctx: &ToolContext) -> Result<Value> {
        let (key, path) = draft_key(&self.ws, args, ctx)?;
        let conn = ctx.db.conn();
        let mut query = conn.prepare(
            "SELECT part, total, content FROM html_draft_parts WHERE draft_key = ?1 ORDER BY part",
        ).db()?;
        let rows = query
            .query_map([key], |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, u64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .db()?;
        let parts = rows
            .collect::<hatch_store::rusqlite::Result<Vec<_>>>()
            .db()?;
        let Some((_, total, _)) = parts.first() else {
            return Err(Error::NotFound("no parts saved for this HTML draft".into()));
        };
        let missing: Vec<_> = (1..=*total)
            .filter(|part| !parts.iter().any(|(saved, _, _)| part == saved))
            .collect();
        if !missing.is_empty() {
            return Err(Error::Invalid(format!(
                "HTML draft still needs parts {missing:?}"
            )));
        }

        let html: String = parts.into_iter().map(|(_, _, content)| content).collect();
        static DOCUMENT: OnceLock<Regex> = OnceLock::new();
        let document = DOCUMENT.get_or_init(|| Regex::new(
            r"(?is)\A\s*(?:<!doctype\s+html\s*>\s*)?<html(?:\s[^>]*|\s*)>.*<body(?:\s[^>]*|\s*)>.*</body\s*>\s*</html\s*>\s*\z"
        ).expect("static HTML document check"));
        if !document.is_match(&html) {
            return Err(Error::Invalid(
                "assembled HTML needs a complete html/body wrapper".into(),
            ));
        }
        if let Some(markers) = args.get("required_markers") {
            let markers = markers
                .as_array()
                .ok_or_else(|| Error::Invalid("required_markers must be an array".into()))?;
            for (index, marker) in markers.iter().enumerate() {
                if !marker
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty() && html.contains(s))
                {
                    return Err(Error::Invalid(format!(
                        "HTML missing required marker {}",
                        index + 1
                    )));
                }
            }
        }
        Ok(json!({"path": path, "content": html}))
    }
}

impl Tool for PublishHtml {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs_publish_html".into(),
            description: "Check and assemble all saved parts of an HTML draft, then propose one normal workspace write for approval. Include literal section headings or source URLs required by the user as required_markers. A complete draft is checked for its html/body wrapper and these markers. After approval the executor writes and reads back the result. Use the same path and draft as fs_stage_html.".into(),
            parameters: json!({"type": "object", "properties": {
                "path": {"type": "string"},
                "draft": {"type": "string"},
                "required_markers": {"type": "array", "items": {"type": "string"}}
            }, "required": ["path", "draft"]}),
        }
    }

    fn class(&self) -> ActionClass {
        ActionClass::WriteFile
    }

    fn plan(&self, args: &Value, ctx: &ToolContext) -> Result<PlannedAction> {
        FsWrite {
            ws: self.ws.clone(),
        }
        .plan(&self.write_args(args, ctx)?, ctx)
    }

    fn to_approval(&self, args: &Value, ctx: &ToolContext) -> Result<Option<NewApproval>> {
        let (key, _) = draft_key(&self.ws, args, ctx)?;
        let mut approval = FsWrite {
            ws: self.ws.clone(),
        }
        .to_approval(&self.write_args(args, ctx)?, ctx)?;
        if let Some(approval) = approval.as_mut() {
            // Draft parts are immutable. A resumed call must find the same
            // approval even though the target's base hash changes after writing.
            approval.idempotency_key = ids::stable_id("publish-html", &[&key]);
        }
        Ok(approval)
    }

    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        Err(Error::Invalid(
            "fs_publish_html only creates approvals".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{execute_approved, ExecutorRegistry, WriteFileExecutor};
    use hatch_policy::{ApprovalQueue, ApprovalStatus};
    use hatch_store::Db;
    use std::sync::Arc;

    #[test]
    fn parts_are_private_until_one_verified_write() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let stage = StageHtml {
            ws: Workspace::new(dir.path()).unwrap(),
        };
        let publish = PublishHtml {
            ws: stage.ws.clone(),
        };
        let mut ctx = ToolContext {
            db: &db,
            now: hatch_core::time::now(),
            tz: chrono_tz::UTC,
            user_email: String::new(),
            user_name: String::new(),
            origin: "chat:survey".into(),
            turn_id: "turn:initial".into(),
            tainted: false,
            call_id: String::new(),
            cancel: Default::default(),
            intent_review: None,
        };
        let first = "<!doctype html><html lang=\"zh\"><body><h1>报告</h1>";
        let last = "<a href=\"https://example.com/source\">来源</a></body></html>";
        let stage_args = |part, content| {
            json!({
                "path": "out/survey.html", "draft": "draft-1", "part": part, "total": 2, "content": content
            })
        };
        let args = json!({
            "path": "./out/survey.html", "draft": "draft-1", "required_markers": ["报告", "https://example.com/source"]
        });
        stage.call(&stage_args(1, first), &ctx).unwrap();
        stage.call(&stage_args(1, first), &ctx).unwrap();
        assert!(stage.call(&stage_args(1, "different"), &ctx).is_err());
        assert!(publish
            .to_approval(&args, &ctx)
            .unwrap_err()
            .to_string()
            .contains("[2]"));

        ctx.turn_id = "turn:resumed".into();
        stage.call(&stage_args(2, last), &ctx).unwrap();
        let mut wrong = args.clone();
        wrong["required_markers"] = json!(["absent"]);
        assert!(publish.to_approval(&wrong, &ctx).is_err());
        ctx.origin = "chat:other".into();
        assert!(publish.to_approval(&args, &ctx).is_err());
        ctx.origin = "chat:survey".into();

        let q = ApprovalQueue::new(&db);
        let submit = || {
            q.submit(
                &publish.to_approval(&args, &ctx).unwrap().unwrap(),
                &ctx.now,
            )
            .unwrap()
            .id()
            .to_string()
        };
        let id = submit();
        assert_eq!(submit(), id);
        assert_eq!(q.list(Some(ApprovalStatus::Pending)).unwrap().len(), 1);
        let file = dir.path().join("out/survey.html");
        assert!(!file.exists());
        q.decide(&id, true, "fixture", &ctx.now).unwrap();
        let executors = ExecutorRegistry::new().with(Arc::new(WriteFileExecutor));
        let result = execute_approved(&db, &executors, &id, &ctx.now).unwrap();
        assert!(format!("{result:?}").contains("回读一致"));
        assert_eq!(submit(), id);
        assert!(q.list(Some(ApprovalStatus::Pending)).unwrap().is_empty());
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            format!("{first}{last}")
        );
    }
}
