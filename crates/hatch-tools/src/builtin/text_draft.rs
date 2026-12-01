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
mod tests {
    use super::*;
    use crate::{execute_approved, ExecutorRegistry, WriteFileExecutor};
    use hatch_policy::{ApprovalQueue, ApprovalStatus};
    use hatch_store::Db;
    use std::sync::Arc;

    fn context<'a>(db: &'a Db, turn: &str) -> ToolContext<'a> {
        ToolContext {
            db,
            now: hatch_core::time::now(),
            tz: chrono_tz::UTC,
            user_email: String::new(),
            user_name: String::new(),
            origin: "chat:survey".into(),
            turn_id: turn.into(),
            tainted: false,
            call_id: String::new(),
            cancel: Default::default(),
            intent_review: None,
        }
    }

    #[test]
    fn parts_are_private_until_one_verified_write() {
        let db = Db::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let stage = StageText {
            ws: Workspace::new(dir.path()).unwrap(),
            legacy_html: true,
        };
        let publish = PublishText {
            ws: stage.ws.clone(),
            legacy_html: true,
        };
        let mut ctx = context(&db, "turn:initial");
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
        let generic = PublishText {
            ws: stage.ws.clone(),
            legacy_html: false,
        };
        let approval = generic.to_approval(&args, &ctx).unwrap().unwrap();
        assert_eq!(q.submit(&approval, &ctx.now).unwrap().id(), id);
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

    #[test]
    fn markdown_plain_text_and_code_resume_and_keep_exact_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let db_path = dir.path().join("state.db");
        let stage = StageText {
            ws: Workspace::new(&project).unwrap(),
            legacy_html: false,
        };
        let publish = PublishText {
            ws: stage.ws.clone(),
            legacy_html: false,
        };
        let executors = ExecutorRegistry::new().with(Arc::new(WriteFileExecutor));

        for (path, start) in [
            ("novel.md", "# 第一章\r\n"),
            ("novel.txt", "第一章\n"),
            ("generated.rs", "// 第一部分\n"),
        ] {
            let draft = "long-draft";
            let total = 35;
            let stage_args = |part, content: &str| {
                json!({
                    "path": path, "draft": draft, "part": part, "total": total, "content": content
                })
            };
            let args = json!({"path": path, "draft": draft});
            let chapter = "段落内容，结尾留一个全角空格。　\n".repeat(320);
            let file = project.join(path);
            {
                let db = Db::open(&db_path).unwrap();
                let ctx = context(&db, "turn:initial");
                stage.call(&stage_args(1, start), &ctx).unwrap();
                stage.call(&stage_args(2, "\r\n\t  "), &ctx).unwrap();
                assert!(!file.exists());
            }

            let db = Db::open(&db_path).unwrap();
            let ctx = context(&db, "turn:resumed");
            let status = stage.call(&args, &ctx).unwrap();
            assert!(
                status.content.contains("已收到 [1, 2]") && status.content.contains("缺少 [3,")
            );
            let excerpt = stage
                .call(&json!({"path": path, "draft": draft, "part": 1}), &ctx)
                .unwrap();
            assert_eq!(excerpt.content, start);
            assert_eq!(excerpt.trust, hatch_core::Trust::Untrusted);
            assert!(publish.to_approval(&args, &ctx).is_err());

            for part in (3..=total).rev() {
                stage.call(&stage_args(part, &chapter), &ctx).unwrap();
            }
            let q = ApprovalQueue::new(&db);
            let approval = publish.to_approval(&args, &ctx).unwrap().unwrap();
            let id = q.submit(&approval, &ctx.now).unwrap().id().to_string();
            assert!(!file.exists());
            q.decide(&id, true, "fixture", &ctx.now).unwrap();
            execute_approved(&db, &executors, &id, &ctx.now).unwrap();
            assert_eq!(
                std::fs::read(file).unwrap(),
                format!("{start}\r\n\t  {}", chapter.repeat(33)).as_bytes()
            );
        }
    }
}
