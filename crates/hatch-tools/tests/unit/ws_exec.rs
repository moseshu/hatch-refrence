use super::*;
use crate::web::SearchHit;
use hatch_store::Db;
use serde_json::json;

struct FakeBackend(Vec<SearchHit>);
impl SearchBackend for FakeBackend {
    fn name(&self) -> String {
        "fake".into()
    }
    fn search(&self, _q: &str, _l: usize) -> Result<Vec<SearchHit>> {
        Ok(self.0.clone())
    }
}

struct FailingBackend;
impl SearchBackend for FailingBackend {
    fn name(&self) -> String {
        "fake".into()
    }
    fn search(&self, _q: &str, _l: usize) -> Result<Vec<SearchHit>> {
        Err(Error::Connector("search: timeout".into()))
    }
}

fn ctx<'a>(db: &'a Db) -> ExecContext<'a> {
    ExecContext { db, now: hatch_core::time::now(), approval_id: "a1", origin: "test", cancel: None }
}

#[test]
fn search_output_dedupes_trims_and_counts() {
    let db = Db::open_in_memory().unwrap();
    let long = "word ".repeat(200);
    let backend = Arc::new(FakeBackend(vec![
        SearchHit { title: "  A   title ".into(), url: "https://x.example/a".into(), snippet: long.clone() },
        SearchHit { title: "dup".into(), url: "https://x.example/a/".into(), snippet: "s".into() },
        SearchHit { title: "B".into(), url: "https://x.example/b".into(), snippet: "short".into() },
    ]));
    let ex = WebSearchExecutor { backend };
    let out = ex.execute(&json!({"query": "q", "limit": 5}), &ctx(&db)).unwrap();
    assert!(out.starts_with("共 2 条结果"), "{out}");
    assert!(out.contains("1. A title"), "{out}");
    assert!(out.contains("2. B"), "{out}");
    assert!(out.contains("…"), "long snippet trimmed with ellipsis");
    assert!(!out.contains("dup"), "duplicate URL dropped");
}

#[test]
fn search_empty_and_error_carry_guidance() {
    let db = Db::open_in_memory().unwrap();
    let ex = WebSearchExecutor { backend: Arc::new(FakeBackend(vec![])) };
    let out = ex.execute(&json!({"query": "q", "limit": 5}), &ctx(&db)).unwrap();
    assert!(out.contains("没有结果") && out.contains("建议"), "{out}");
    assert!(out.contains("自有数据库"), "site-database hint missing: {out}");
    let ex = WebSearchExecutor { backend: Arc::new(FailingBackend) };
    let e = ex.execute(&json!({"query": "q", "limit": 5}), &ctx(&db)).unwrap_err();
    assert!(e.to_string().contains("timeout") && e.to_string().contains("建议"), "{e}");
    assert!(e.to_string().contains("自有数据库"), "site-database hint missing: {e}");
}

#[test]
fn search_success_suggests_verifying_conflicting_candidates() {
    let db = Db::open_in_memory().unwrap();
    let backend = Arc::new(FakeBackend(vec![SearchHit {
        title: "T".into(),
        url: "https://x.example/a".into(),
        snippet: "s".into(),
    }]));
    let ex = WebSearchExecutor { backend };
    let out = ex.execute(&json!({"query": "q", "limit": 5}), &ctx(&db)).unwrap();
    assert!(out.contains("核对"), "verify note missing: {out}");
}

#[test]
fn exec_guidance_covers_failure_modes() {
    let ok = hatch_sandbox::RunOutput { exit_code: Some(0), ..Default::default() };
    assert!(exec_guidance(&ok).is_none());
    let cancelled = hatch_sandbox::RunOutput { cancelled: true, ..Default::default() };
    assert!(exec_guidance(&cancelled).is_none());
    let timed = hatch_sandbox::RunOutput { timed_out: true, ..Default::default() };
    assert!(exec_guidance(&timed).unwrap().contains("timeout_secs"));
    let failed = hatch_sandbox::RunOutput { exit_code: Some(2), ..Default::default() };
    let g = exec_guidance(&failed).unwrap();
    assert!(g.contains("exit=2") && g.contains("stderr"), "{g}");
    let killed = hatch_sandbox::RunOutput::default();
    assert!(exec_guidance(&killed).unwrap().contains("无退出码"));
}

/// A command that ended by itself has a result, whatever its exit code; one
/// cut off may have done any part of its work.
#[test]
fn a_command_cut_off_has_an_unknown_outcome() {
    let ended = |code| hatch_sandbox::RunOutput { exit_code: Some(code), ..Default::default() };
    for out in [ended(0), ended(2)] {
        assert_eq!(settled("receipt".into(), &out).unwrap(), "receipt");
    }
    for out in [
        hatch_sandbox::RunOutput { timed_out: true, exit_code: Some(137), ..Default::default() },
        hatch_sandbox::RunOutput { cancelled: true, exit_code: Some(137), ..Default::default() },
        hatch_sandbox::RunOutput::default(),
    ] {
        match settled("receipt".into(), &out) {
            Err(Error::UnknownOutcome(told)) => assert_eq!(told, "receipt"),
            other => panic!("{out:?}: {other:?}"),
        }
    }
}

#[test]
fn fetch_guidance_maps_each_error_kind() {
    assert!(fetch_guidance(Error::Denied("x".into())).to_string().contains("安全策略"));
    assert!(fetch_guidance(Error::NotFound("x".into())).to_string().contains("域名"));
    assert!(fetch_guidance(Error::Connector("HTTP 404 Not Found".into())).to_string().contains("web_search"));
    assert!(fetch_guidance(Error::Connector("timed out".into())).to_string().contains("重试"));
    assert!(fetch_guidance(Error::Invalid("x".into())).to_string().contains("文本页面"));
}

#[test]
fn cap_head_tail_keeps_both_ends_and_counts_omitted() {
    let s = format!("{}{}{}", "a".repeat(100), "b".repeat(100), "c".repeat(100));
    let out = cap_head_tail(&s, 90);
    assert!(out.starts_with("aaa") && out.ends_with("ccc"), "{out}");
    assert!(out.contains("中间省略 210 字符"), "{out}");
    assert_eq!(cap_head_tail("short", 90), "short");
}

#[test]
fn tidy_snippet_collapses_and_truncates() {
    assert_eq!(tidy_snippet("  a\n\n b\t c ", 10), "a b c");
    let out = tidy_snippet(&"x".repeat(50), 10);
    assert_eq!(out.chars().count(), 11);
    assert!(out.ends_with('…'));
}
