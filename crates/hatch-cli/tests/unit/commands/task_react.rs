use super::*;

#[test]
fn caps_default_when_params_leave_them_zero() {
    let params = RunParams {
        version: 1,
        kind: "react".into(),
        source: "fixture".into(),
        world: None,
        out_dir: None,
        title: "调研".into(),
        prompt: None,
        timezone: "Asia/Shanghai".into(),
        gmail_query: "is:unread".into(),
        gmail_max: 10,
        gmail_user: None,
        gmail_name: None,
        invite: None,
        max_model_calls: 0,
        lease_ttl_secs: 0,
        mode: "bounded-react".into(),
        driver: None,
        react_max_steps: 0,
        react_max_tool_calls: 0,
        react_timeout_secs: 0,
        may_propose: Default::default(),
    };
    let caps = ReactCaps::from_params(&params);
    assert_eq!((caps.max_steps, caps.max_tool_calls, caps.timeout_secs), (6, 20, 300));
}
