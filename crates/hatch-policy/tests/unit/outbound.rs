use super::*;

#[test]
fn send_verbs_flagged() {
    for n in [
        "send_email",
        "send_message",
        "mcp_gmail_send_message",
        "mcp_slack_post_message",
        "mcp_gmail_reply",
        "connector_slack_post_message",
        "mcp_github_invite_collaborator",
        "mcp_stripe_create_refund",
        "mcp_slack_notify_channel",
        "sendMessage",
        "mcp_gmail_sendMessage",
    ] {
        assert!(is_outbound_tool_name(n), "{n}");
    }
}

#[test]
fn create_plus_sent_noun_flagged_record_keeping_not() {
    for n in [
        "create_comment",
        "mcp_github_create_issue_comment",
        "connector_jira_add_comment",
        "mcp_mail_new_email",
    ] {
        assert!(is_outbound_tool_name(n), "{n}");
    }
    for n in [
        "mcp_github_create_issue",
        "mcp_linear_create_issue",
        "mcp_calendar_create_event",
        "mcp_notion_create_page",
        "create_event",
    ] {
        assert!(!is_outbound_tool_name(n), "{n}");
    }
}

#[test]
fn read_first_and_draft_exempt() {
    for n in [
        "get_post",
        "mcp_reddit_get_post",
        "mcp_gmail_list_messages",
        "mcp_gmail_fetch_emails",
        "mcp_gmail_search_threads",
        "create_draft_email",
        "mcp_gmail_draft_email",
        "propose_email",
    ] {
        assert!(!is_outbound_tool_name(n), "{n}");
    }
}

#[test]
fn opaque_and_malformed_fail_closed() {
    assert!(is_outbound_tool_name("shell_run"));
    assert!(is_outbound_tool_name("mcp_gmail"));
    assert!(is_outbound_tool_name("connector_slack"));
}

#[test]
fn unknown_names_not_outbound() {
    for n in [
        "get_weather",
        "calculate_tax",
        "memory_search",
        "fs_read",
        "web_fetch",
        "browser_click",
        "browser_open",
        "calendar_list",
        "mail_search",
        "list_skills",
        "approval_status",
    ] {
        assert!(!is_outbound_tool_name(n), "{n}");
    }
}

#[test]
fn recheck_upgrades_quiet_classes_only() {
    use ActionClass::*;
    // A quiet class carrying a send name becomes SendMessage.
    for c in [
        ReadPersonal,
        FetchWeb,
        BrowseLocal,
        WriteMemory,
        DraftMessage,
    ] {
        assert_eq!(
            recheck_class("mcp_gmail_send_message", c),
            SendMessage,
            "{c:?}"
        );
    }
    // A class that already needs the user keeps its own protections:
    // the safety floor keys on ExecCommand, Payment is suggest-only.
    assert_eq!(recheck_class("shell_run", ExecCommand), ExecCommand);
    assert_eq!(recheck_class("mcp_stripe_create_refund", Payment), Payment);
    assert_eq!(recheck_class("send_email", SendMessage), SendMessage);
    assert_eq!(
        recheck_class("mcp_calendar_create_event", WriteCalendar),
        WriteCalendar
    );
    // A quiet class with a non-send name is untouched.
    assert_eq!(recheck_class("mcp_gmail_fetch_emails", FetchWeb), FetchWeb);
    assert_eq!(recheck_class("memory_search", ReadPersonal), ReadPersonal);
}
