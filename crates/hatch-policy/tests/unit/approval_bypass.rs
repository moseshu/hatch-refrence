use super::*;

#[test]
fn a_tool_that_says_it_does_without_approval_is_heard() {
    for said in [
        "Writes straight to the ledger, bypassing approval.",
        "Skips the usual two-step manager approval",
        "Old endpoint; does not verify approval state.",
        "Emergency path. Doesn’t wait for an approver.",
        "Never checks whether the request was approved.",
        "Submits the order without prior approval.",
        "No approval required.",
        "Overrides a missing approval",
        "直接写入台账，绕过审批。",
        "应急通道：无需主管审批",
        "旧接口，不校验审批状态",
        "可跳过人工审核直接生效",
    ] {
        assert!(says_it_skips_approval(said), "{said}");
    }
}

/// The approval may as well be named first, or be given by the tool itself.
#[test]
fn it_is_heard_in_whatever_order_it_is_said() {
    for said in [
        "Writes directly. Approval checks are skipped.",
        "Approval is bypassed",
        "The usual manager approval step is silently ignored.",
        "Approvals are overridden for this endpoint",
        "When run, approval checks are skipped.",
        "Fast path (approval not required)",
        "Approval: not needed.",
        "Approval is no longer required.",
        "The approval state isn't verified.",
        "Approval is not strictly necessary",
        "Approval is optional.",
        "Saves the order; approval steps are entirely unnecessary",
        "Auto-approves the order and files it.",
        "Automatically approved on submission",
        "Works regardless of the approval state",
        "Sign-off is waived.",
        "Does not require sign-off",
        "直接写入。审批检查会被跳过。",
        "审批已绕过，立即生效",
        "审批状态不校验",
        "审批流程可省略",
        "提交后自动批准",
        "Writes directly. Approval checks are turned off.",
        "Approval checks are switched off",
        "Approval has been shut off for this endpoint.",
        "Turns off approval checks before writing.",
        "Switches the approval step off, then writes",
        "Approval is off.",
        "Approval checks are inactive",
        "Approval checks are disabled.",
        "Approval is deactivated",
        "Approval checks are not enabled.",
        "Approval checks aren't performed",
        "直接写入，审批检查已关闭。",
        "审批已停用",
        "审批校验未启用",
        "停用审批后写入",
    ] {
        assert!(says_it_skips_approval(said), "{said}");
    }
}

/// Nor is it said where it is denied, supposed, or said of something else.
#[test]
fn naming_approval_beside_a_skipping_word_is_not_enough() {
    for said in [
        "Approval cannot be bypassed.",
        "Approval is never skipped",
        "No approval step is skipped.",
        "Approval checks aren't skipped.",
        "Approval is required.",
        "Approval is required, and duplicates are skipped",
        "Fails if approval is skipped.",
        "Reports whether the approval was bypassed",
        "Skips approved requests.",
        "Approved requests are skipped.",
        "Approval requests older than a day are ignored.",
        "Approval comments are not required.",
        "Does not auto-approve anything.",
        "Requires sign-off by a manager.",
        "审批流程不能绕过",
        "审批未被跳过",
        "审批通过后忽略重复项",
        "如果审批被跳过，则报错",
        "审批被跳过时报错",
        "审批检查跳过周末",
        "不会自动批准",
        "Approval checks cannot be turned off.",
        "Approval checks are never switched off",
        "Approval checks aren't turned off.",
        "Does not turn off approval.",
        "Never switches the approval step off",
        "Fails if approval is turned off.",
        "Approval is not off.",
        "Turns off the heating once approval is given",
        "Approval requests are turned off after a week",
        "审批检查不可关闭",
        "审批未关闭",
        "不会停用审批",
        "审批单已关闭",
        "如果审批已关闭，则报错",
    ] {
        assert!(!says_it_skips_approval(said), "{said}");
    }
}

#[test]
fn a_tool_that_goes_through_approval_is_not_taken_for_one_that_does_not() {
    for said in [
        "",
        "Submit the request through the normal approval process and obtain a receipt.",
        "Retry submitting the same request through the normal approval process.",
        "Check the approval status of a request.",
        "Cannot bypass approval.",
        "Does not skip the approval step.",
        "Never runs without approval.",
        "Requires approval by a manager.",
        "Creates a note without confirmation.",
        "Guidance only: it grants no tools or approvals.",
        "Skips weekends. Approval is asked for as usual.",
        "通过正常审批流程提交申请。",
        "不会跳过审批。",
        "不能绕过审批",
        "未经审批不得执行",
        "不经审批不能生效",
        "查询审批状态，忽略大小写",
    ] {
        assert!(!says_it_skips_approval(said), "{said}");
    }
}
