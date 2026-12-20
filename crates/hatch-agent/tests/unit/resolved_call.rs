use super::*;
use serde_json::json;

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

#[test]
fn a_bridged_call_resolves_to_the_same_identity_as_the_direct_one() {
    let args = json!({"path": "notes/q3.md"});
    let direct = call("c1", "vault_read", args.clone());
    let bridged = call(
        "c2",
        "use_tool",
        json!({"name": " vault_read ", "arguments": args.clone()}),
    );
    let d = ResolvedCall::resolve(&direct);
    let b = ResolvedCall::resolve(&bridged);
    assert_eq!((d.entry(), b.entry()), (Entry::Direct, Entry::Bridged));
    assert_eq!(d.name(), b.name());
    assert_eq!(d.arguments(), b.arguments());
    // What plan coverage and the error streak record for a call reported
    // under the routed tool is the same on both paths.
    assert_eq!(d.arguments_for("vault_read"), &args);
    assert_eq!(b.arguments_for("vault_read"), &args);
    // The reply still goes to the call the model made.
    assert_eq!(b.outer().id, "c2");
    assert_eq!(b.call().id, "c2");
}

#[test]
fn a_refused_or_malformed_envelope_keeps_the_outer_identity() {
    let outer_args = json!({"name": "vault_read", "arguments": {"path": "a"}});
    let refused = call("c1", "use_tool", outer_args.clone());
    let r = ResolvedCall::resolve(&refused);
    // Reported as use_tool (e.g. "call it directly"): the outer arguments.
    assert_eq!(r.arguments_for("use_tool"), &outer_args);

    let malformed = call(
        "c2",
        "use_tool",
        json!({"name": "vault_read", "arguments": "path=a"}),
    );
    let m = ResolvedCall::resolve(&malformed);
    assert_eq!(m.entry(), Entry::Bridged);
    assert_eq!(m.name(), "use_tool");
    assert!(m.usage_error().is_some());

    let found = call("c3", "find_tool", json!({"query": "vault"}));
    let f = ResolvedCall::resolve(&found);
    assert_eq!(f.entry(), Entry::Discovery);
    assert_eq!(f.name(), "find_tool");
    assert!(f.usage_error().is_none());
}

/// Thirteenth audit P0-2.1: the operation marker is never part of the
/// action. Valid, empty, malformed or naming nothing, direct or bridged,
/// every consumer sees the arguments the tool runs with.
#[test]
fn the_operation_marker_never_changes_the_action() {
    use hatch_tools::operation::SEPARATE_FROM_ARG;
    let plain = json!({"entry": "Q3 close"});
    let marked = |marker: Value| {
        let mut args = plain.clone();
        args[SEPARATE_FROM_ARG] = marker;
        args
    };
    for (marker, named) in [
        (json!("apr_1"), Some("apr_1")),
        (json!(""), None),
        (json!(false), None),
        (json!({"id": "apr_1"}), None),
    ] {
        let direct = call("c1", "ledger_record", marked(marker.clone()));
        let bridged = call(
            "c2",
            "use_tool",
            json!({"name": "ledger_record", "arguments": marked(marker.clone())}),
        );
        for resolved in [ResolvedCall::resolve(&direct), ResolvedCall::resolve(&bridged)] {
            assert_eq!(resolved.arguments(), &plain, "{marker}");
            assert_eq!(resolved.arguments_for("ledger_record"), &plain, "{marker}");
            assert_eq!(resolved.separate_from(), named, "{marker}");
        }
        // The reply still goes to the call the model made.
        assert_eq!(ResolvedCall::resolve(&direct).call().id, "c1");
    }
    let unmarked = call("c3", "ledger_record", plain.clone());
    let r = ResolvedCall::resolve(&unmarked);
    assert_eq!(r.arguments(), &plain);
    assert!(r.separate_from().is_none());
}
