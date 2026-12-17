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
