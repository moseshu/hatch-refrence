//! A direct action already carried out is not recorded to run again by the
//! same operation (thirteenth audit P0-1), and nothing else is locked out.

use super::*;
use hatch_core::time::parse_rfc3339;
use serde_json::json;

fn now() -> Timestamp {
    parse_rfc3339("2026-11-12T00:00:00Z").unwrap()
}

const OWNER: &str = "chat:s";

fn contract(origin: Option<&str>) -> String {
    let mut c = json!({"tool": "ledger_record", "arguments": {"entry": "Q3 close"}});
    if let Some(origin) = origin {
        c[CONTRACT_ORIGIN] = json!(origin);
    }
    c.to_string()
}

/// Record and finish the write under `key`, as having run under `origin`.
fn carried_out(store: &VerificationStore, key: &str, origin: Option<&str>) {
    let begun = store
        .begin_direct(
            OWNER,
            key,
            "ledger_record",
            &json!({"entry": "Q3 close"}),
            &contract(origin),
            VerificationMode::Off,
            &now(),
        )
        .unwrap();
    assert_eq!(begun, DirectBegin::Started);
    store
        .executed(&Executed {
            owner: OWNER,
            version: 0,
            step: key,
            output: "recorded",
            receipt: "",
            approval: "",
            now: &now(),
        })
        .unwrap();
}

fn begin(
    store: &VerificationStore,
    key: &str,
    origin: &str,
    independent: bool,
    arguments: serde_json::Value,
) -> DirectBegin {
    let independent = move |_: &OpenIntent| -> Result<bool> { Ok(independent) };
    let replay = Replay {
        origin,
        independent: &independent,
    };
    let contract = serde_json::json!({
        "tool": "ledger_record",
        "arguments": arguments,
        CONTRACT_ORIGIN: origin,
    })
    .to_string();
    store
        .begin_direct_for(
            OWNER,
            key,
            "ledger_record",
            &arguments,
            &contract,
            VerificationMode::Off,
            &now(),
            Some(&replay),
        )
        .unwrap()
}

#[test]
fn the_same_operation_does_not_record_a_done_action_again() {
    let db = Db::open_in_memory().unwrap();
    let store = VerificationStore::new(&db);
    carried_out(&store, "direct:a", Some(OWNER));
    let again = begin(&store, "direct:b", OWNER, false, json!({"entry": "Q3 close"}));
    assert!(matches!(again, DirectBegin::Done(ref o) if o.key == "direct:a"), "{again:?}");
    // A record that kept no origin ran under its conversation's own; and
    // another entry of the conversation that names no run is the same run.
    let db = Db::open_in_memory().unwrap();
    let store = VerificationStore::new(&db);
    carried_out(&store, "direct:a", None);
    let again = begin(&store, "direct:b", "wake:s", false, json!({"entry": "Q3 close"}));
    assert!(matches!(again, DirectBegin::Done(_)), "{again:?}");
}

#[test]
fn other_operations_and_other_actions_are_not_held() {
    let db = Db::open_in_memory().unwrap();
    let store = VerificationStore::new(&db);
    carried_out(&store, "direct:a", Some("scheduled:daily#run:r1"));
    // Another run of the recurring origin.
    let next = begin(&store, "direct:b", "scheduled:daily#run:r2", false, json!({"entry": "Q3 close"}));
    assert_eq!(next, DirectBegin::Started);
    // Shown independent (two distinct plan steps).
    let db = Db::open_in_memory().unwrap();
    let store = VerificationStore::new(&db);
    carried_out(&store, "direct:a", Some(OWNER));
    assert_eq!(begin(&store, "direct:b", OWNER, true, json!({"entry": "Q3 close"})), DirectBegin::Started);
    // Another action.
    let db = Db::open_in_memory().unwrap();
    let store = VerificationStore::new(&db);
    carried_out(&store, "direct:a", Some(OWNER));
    assert_eq!(begin(&store, "direct:b", OWNER, false, json!({"entry": "Q4 close"})), DirectBegin::Started);
    // Without a replay check, nothing carried out holds the action.
    assert_eq!(
        store
            .begin_direct(
                OWNER,
                "direct:c",
                "ledger_record",
                &json!({"entry": "Q3 close"}),
                &contract(Some(OWNER)),
                VerificationMode::Off,
                &now(),
            )
            .unwrap(),
        DirectBegin::Started
    );
}
