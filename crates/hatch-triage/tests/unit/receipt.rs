use super::*;

#[test]
fn renders_three_sections() {
    let mut r = Receipt {
        run_id: "run_1".into(),
        source: "fixture".into(),
        ..Default::default()
    };
    r.by_category.insert("reply".into(), 1);
    r.approvals_queued.push(("apr_1".into(), "回复李雷".into()));
    r.budget_stopped = true;
    let md = r.render_markdown();
    for h in [
        "### 已完成",
        "### 未完成",
        "### 待你决定",
        "hatch approvals show apr_1",
        "预算已用尽",
        "没有发出任何邮件",
    ] {
        assert!(md.contains(h), "missing {h}");
    }
}
