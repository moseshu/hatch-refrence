use super::*;

#[test]
fn completeness_check_keeps_the_approval_and_does_not_start_a_turn() {
    let messages = [
        ChatMessage::user("处理待审批操作"),
        ChatMessage::user("审批结果：\n- apr_123abc（写文件）：已批准并执行"),
        ChatMessage::user(hatch_agent::completeness::completeness_note(
            "处理待审批操作",
            &["fs_write to report.md".into()],
        )),
    ];
    assert_eq!(messages.iter().filter(|message| is_user_turn(message)).count(), 2);
    assert_eq!(approval_id(&messages).as_deref(), Some("apr_123abc"));
    assert_eq!(approval_id(&[ChatMessage::user("- apr_123abc（普通消息）")]), None);
}
