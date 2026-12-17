//! Stage bounded UTF-8 text parts inside the session database, then use the normal
//! workspace write approval for the assembled file.

use super::fs_write::{normalised_rel, FsWrite};
use crate::checkpoint::MAX_SNAPSHOT_BYTES;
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

const MAX_PART_BYTES: usize = 16 * 1024;
const MAX_PARTS: u64 = MAX_SNAPSHOT_BYTES / MAX_PART_BYTES as u64;

pub(super) struct StageText {
    pub ws: Workspace,
    pub legacy_html: bool,
}

pub(super) struct PublishText {
    pub ws: Workspace,
    pub legacy_html: bool,
}

fn draft_key(
    ws: &Workspace,
    args: &Value,
    ctx: &ToolContext,
    legacy_html: bool,
) -> Result<(String, String)> {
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
    if legacy_html && !is_html_path(&path) {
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

fn is_html_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html"))
}

impl Tool for StageText {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: if self.legacy_html { "fs_stage_html" } else { "fs_stage_text" }.into(),
            description: if self.legacy_html {
                "Legacy HTML draft tool. Use fs_stage_text for new drafts."
            } else {
                "Stage one part of a long UTF-8 text file (Markdown, plain text, code, HTML, etc.) privately in this session. Choose a draft id and total; put exactly the intended spaces and line breaks in each part. Each part is immutable and an identical resend is safe. Call with only path and draft to check progress. Add part alone to read that saved part, or provide part, total and content together to save one. When all parts are saved, call fs_publish_text. Staging creates no workspace file or approval."
            }.into(),
            parameters: json!({"type": "object", "properties": {
                "path": {"type": "string", "description": "workspace output path"},
                "draft": {"type": "string", "description": "stable draft id for this document"},
                "part": {"type": "integer", "minimum": 1, "maximum": MAX_PARTS},
                "total": {"type": "integer", "minimum": 1, "maximum": MAX_PARTS},
                "content": {"type": "string", "description": "one part, at most 16 KiB. Aim for about 1000 output tokens of text per call under the default 4096-token limit, leaving room for tool arguments and reasoning. Use smaller parts if the configured limit is lower."}
            }, "required": if self.legacy_html { vec!["path", "draft", "part", "total", "content"] } else { vec!["path", "draft"] }}),
        }
    }

    // Private session bookkeeping. Only PublishText changes a workspace file.
    fn class(&self) -> ActionClass {
        ActionClass::ReadPersonal
    }

    fn call(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let (key, path) = draft_key(&self.ws, args, ctx, self.legacy_html)?;
        if !self.legacy_html && args.get("total").is_none() && args.get("content").is_none() {
            let conn = ctx.db.conn();
            if let Some(part) = args.get("part") {
                let part = part
                    .as_u64()
                    .filter(|part| (1..=MAX_PARTS).contains(part))
                    .ok_or_else(|| Error::Invalid(format!("expected 1 ≤ part ≤ {MAX_PARTS}")))?;
                let content: String = conn
                    .query_row(
                        "SELECT content FROM html_draft_parts WHERE draft_key = ?1 AND part = ?2",
                        params![key, part],
                        |row| row.get(0),
                    )
                    .optional()
                    .db()?
                    .ok_or_else(|| {
                        Error::NotFound(format!("text draft part {part} has not been saved"))
                    })?;
                return Ok(ToolOutput::untrusted(content));
            }
            let mut query = conn
                .prepare(
                    "SELECT part, total FROM html_draft_parts WHERE draft_key = ?1 ORDER BY part",
                )
                .db()?;
            let mut rows = query.query([key]).db()?;
            let Some(first) = rows.next().db()? else {
                return Err(Error::NotFound("no parts saved for this text draft".into()));
            };
            let total: u64 = first.get(1).db()?;
            let mut saved: Vec<u64> = vec![first.get(0).db()?];
            while let Some(row) = rows.next().db()? {
                saved.push(row.get(0).db()?);
            }
            let missing = missing_parts(total, &saved);
            return Ok(ToolOutput::system(format!(
                "{path} 共 {total} 段，已收到 {saved:?}，缺少 {missing:?}。"
            )));
        }
        let part = args["part"].as_u64().unwrap_or(0);
        let total = args["total"].as_u64().unwrap_or(0);
        if part == 0 || part > total || total > MAX_PARTS {
            return Err(Error::Invalid(format!(
                "expected 1 ≤ part ≤ total ≤ {MAX_PARTS}"
            )));
        }
        let content = if self.legacy_html {
            arg_str(args, "content")?
        } else {
            args["content"]
                .as_str()
                .ok_or_else(|| Error::Invalid("missing string argument `content`".into()))?
        };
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

impl PublishText {
    fn write_args(&self, args: &Value, ctx: &ToolContext) -> Result<Value> {
        let (key, path) = draft_key(&self.ws, args, ctx, self.legacy_html)?;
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
            return Err(Error::NotFound("no parts saved for this text draft".into()));
        };
        let saved: Vec<_> = parts.iter().map(|(part, _, _)| *part).collect();
        let missing = missing_parts(*total, &saved);
        if !missing.is_empty() {
            return Err(Error::Invalid(format!(
                "text draft still needs parts {missing:?}"
            )));
        }

        let text: String = parts.into_iter().map(|(_, _, content)| content).collect();
        if self.legacy_html {
            check_html_document(&text)?;
        }
        if let Some(markers) = args.get("required_markers") {
            let markers = markers
                .as_array()
                .ok_or_else(|| Error::Invalid("required_markers must be an array".into()))?;
            for (index, marker) in markers.iter().enumerate() {
                if !marker
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty() && text.contains(s))
                {
                    return Err(Error::Invalid(format!(
                        "text draft missing required marker {}",
                        index + 1
                    )));
                }
            }
        }
        Ok(json!({"path": path, "content": text}))
    }
}

impl Tool for PublishText {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: if self.legacy_html { "fs_publish_html" } else { "fs_publish_text" }.into(),
            description: if self.legacy_html {
                "Legacy full HTML document publisher. Use fs_publish_text for new drafts."
            } else {
                "Assemble a UTF-8 text draft in part order, verify completeness and any requested literal markers, then submit one workspace write through the normal approval policy. Use the same path and draft as fs_stage_text. Once written, the executor reads back the exact bytes."
            }.into(),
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
        let (key, path) = draft_key(&self.ws, args, ctx, self.legacy_html)?;
        let mut approval = FsWrite {
            ws: self.ws.clone(),
        }
        .to_approval(&self.write_args(args, ctx)?, ctx)?;
        if let Some(approval) = approval.as_mut() {
            // Draft parts are immutable. A resumed call must find the same
            // approval even though the target's base hash changes after writing.
            // Existing .html drafts and approvals use this namespace.
            let namespace = if is_html_path(&path) {
                "publish-html"
            } else {
                "publish-text"
            };
            approval.idempotency_key = ids::stable_id(namespace, &[&key]);
        }
        Ok(approval)
    }

    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        Err(Error::Invalid(format!(
            "{} only creates approvals",
            self.name()
        )))
    }
}

fn missing_parts(total: u64, saved: &[u64]) -> Vec<u64> {
    (1..=total)
        .filter(|part| saved.binary_search(part).is_err())
        .collect()
}

// Old HTML-specific callers still get the original full-document check.
fn check_html_document(html: &str) -> Result<()> {
    static DOCUMENT: OnceLock<Regex> = OnceLock::new();
    let document = DOCUMENT.get_or_init(|| Regex::new(
        r"(?is)\A\s*(?:<!doctype\s+html\s*>\s*)?<html(?:\s[^>]*|\s*)>.*<body(?:\s[^>]*|\s*)>.*</body\s*>\s*</html\s*>\s*\z"
    ).expect("static HTML document check"));
    if !document.is_match(html) {
        return Err(Error::Invalid(
            "assembled HTML needs a complete html/body wrapper".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/builtin/text_draft.rs"]
mod tests;
