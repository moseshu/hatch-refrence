use super::*;

#[test]
fn report_carries_layer_breakdown() {
    let r = TurnReport::default();
    assert_eq!(r.layers, LayerTokens::default());
    assert_eq!(r.layers.total(), 0);
    let mut r = TurnReport {
        layers: LayerTokens { spec: 5, history: 7, ..Default::default() },
        ..Default::default()
    };
    assert_eq!(r.layers.spec, 5);
    assert_eq!(r.layers.history, 7);
    assert_eq!(r.layers.total(), 12);
    r.layers.spec = 6;
    assert_eq!(r.layers.total(), 13, "the breakdown is carried, not recomputed");
}

#[test]
fn cancelled_receipt_is_honest() {
    let mut r = TurnReport { steps: 3, tool_calls: vec!["fs_read".into(), "fs_read".into(), "shell_run".into()], ..Default::default() };
    r.stop = StopReason::Cancelled("Ctrl-C".into());
    let s = r.receipt();
    assert!(s.contains("已按你的要求停止（Ctrl-C），停在第 3 步"), "{s}");
    assert!(s.contains("fs_read×2、shell_run×1"));
    assert!(s.contains("不会回滚"));
    assert!(r.is_cancelled());
    r.stop = StopReason::Answered;
    assert_eq!(r.receipt(), "已回答。");
    assert_eq!(r.stop, StopReason::Answered);
}
