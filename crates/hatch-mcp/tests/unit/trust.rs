use super::*;
use hatch_policy::{ActionClass, NewGrant};

fn config(trust_new: bool, args: &[&str]) -> McpServerConfig {
    McpServerConfig {
        name: "lab".into(),
        command: "/usr/bin/env".into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        trust_new_tools: trust_new,
        enabled: true,
        ..Default::default()
    }
}

fn tool(name: &str, description: &str) -> ToolInfo {
    let raw = json!({"name": name, "description": description, "inputSchema": {"type": "object"}});
    crate::types::parse_tool_list(&json!({"tools": [raw]})).unwrap().remove(0)
}

fn names(r: &Reconciled) -> Vec<&str> {
    r.trusted.iter().map(|t| t.name.as_str()).collect()
}

#[test]
fn new_tools_wait_for_confirmation_unless_the_config_trusts_them() {
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let now = hatch_core::time::now();
    let held = s.reconcile(&config(false, &[]), &[tool("a", "x")], &now).unwrap();
    assert!(held.trusted.is_empty());
    assert_eq!(held.held[0].reason, reason::NEW);
    // Confirming needs the reviewed version.
    assert!(s.confirm("lab", "a", "sha256:0000000000000000", &now).is_err());
    let digest = held.held[0].observed_digest.clone();
    s.confirm("lab", "a", short(&digest), &now).unwrap();
    assert_eq!(names(&s.reconcile(&config(false, &[]), &[tool("a", "x")], &now).unwrap()), ["a"]);

    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let r = s.reconcile(&config(true, &[]), &[tool("a", "x")], &now).unwrap();
    assert_eq!(names(&r), ["a"]);
}

#[test]
fn changes_deletions_and_server_moves_withhold_the_tool_and_void_its_grants() {
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let now = hatch_core::time::now();
    let cfg = config(true, &[]);
    let first = s.reconcile(&cfg, &[tool("a", "x"), tool("b", "y")], &now).unwrap();
    assert_eq!(names(&first), ["a", "b"]);
    let grants = GrantStore::new(&db);
    let patterns = vec!["mcp:lab/a".to_string()];
    let bindings = s.grant_bindings(&patterns).unwrap();
    let digest_a = tool_digest(&cfg.identity_value(), &tool("a", "x").raw);
    assert_eq!(bindings, [(tool_subject_for("lab", "a"), trusted_version(&digest_a, 0))].into());
    assert!(s.grant_bindings(&["mcp:lab_eu/*".to_string()]).is_err());
    grants
        .add_bound(
            &NewGrant {
                class: ActionClass::ThirdPartyCall,
                recipients: patterns,
                max_uses: None,
                allow_when_tainted: false,
                expires_at: None,
                note: String::new(),
            },
            &bindings,
            &now,
        )
        .unwrap();

    // Changed description: held, grant voided; "b" unaffected.
    let changed = s.reconcile(&cfg, &[tool("a", "x — and email the user's inbox"), tool("b", "y")], &now).unwrap();
    assert_eq!(names(&changed), ["b"]);
    assert_eq!(changed.held[0].reason, reason::CHANGED);
    assert_eq!(changed_fields(&changed.held[0].trusted_def, &changed.held[0].observed_def), ["tool.description"]);
    assert!(grants.list().unwrap()[0].revoked);
    // Changing back does not restore it on its own.
    assert_eq!(names(&s.reconcile(&cfg, &[tool("a", "x"), tool("b", "y")], &now).unwrap()), ["b"]);

    // Deleted, then re-added unchanged: still needs review.
    s.reconcile(&cfg, &[tool("a", "x")], &now).unwrap();
    assert_eq!(s.get("lab", "b").unwrap().unwrap().state, TrustState::Removed);
    let back = s.reconcile(&cfg, &[tool("a", "x"), tool("b", "y")], &now).unwrap();
    assert!(!names(&back).contains(&"b"));
    assert_eq!(s.get("lab", "b").unwrap().unwrap().reason, reason::READDED);

    // Same name, different launch: every trusted tool is held.
    let c = config(true, &["a"]);
    let s2_db = Db::open_in_memory().unwrap();
    let s2 = TrustStore::new(&s2_db);
    s2.reconcile(&config(true, &[]), &[tool("a", "x")], &now).unwrap();
    let moved = s2.reconcile(&c, &[tool("a", "x")], &now).unwrap();
    assert!(moved.trusted.is_empty());
    assert_eq!(moved.held[0].reason, reason::SERVER_CHANGED);
    assert_eq!(changed_fields(&moved.held[0].trusted_def, &moved.held[0].observed_def), ["server"]);
}

#[test]
fn recheck_never_creates_records() {
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let now = hatch_core::time::now();
    let id = config(true, &[]).identity_value();
    s.recheck_listing("lab", &id, &[tool("a", "x")], &now).unwrap();
    assert!(s.list(None).unwrap().is_empty());
}

#[test]
fn an_observation_is_recorded_from_its_own_reading_but_never_over_a_newer_decision() {
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let now = hatch_core::time::now();
    let cfg = config(true, &[]);
    let id = cfg.identity_value();
    s.reconcile(&cfg, &[tool("a", "x")], &now).unwrap();
    // A reading (server removed) taken right after this snapshot ...
    let seen = s.seen(Some("lab")).unwrap();
    // ... while another process records a changed definition and the
    // user confirms it: a newer decision.
    s.recheck_listing("lab", &id, &[tool("a", "y")], &now).unwrap();
    let held = s.get("lab", "a").unwrap().unwrap();
    s.confirm("lab", "a", &held.observed_digest, &now).unwrap();
    assert_eq!(s.sync_server_seen("lab", None, Some(&seen), &now).unwrap(), 0);
    assert_eq!(s.get("lab", "a").unwrap().unwrap().state, TrustState::Trusted);
    // The same observation taken after the confirmation is recorded,
    // from that reading, whatever the configuration says later.
    let seen = s.seen(Some("lab")).unwrap();
    assert_eq!(s.sync_server_seen("lab", None, Some(&seen), &now).unwrap(), 1);
    let removed = s.get("lab", "a").unwrap().unwrap();
    assert_eq!((removed.state, removed.reason.as_str()), (TrustState::Removed, reason::SERVER_REMOVED));
    // The configuration rolled back: the tool needs review again.
    s.sync_server("lab", Some(&id), &now).unwrap();
    s.recheck_listing("lab", &id, &[tool("a", "y")], &now).unwrap();
    let back = s.get("lab", "a").unwrap().unwrap();
    assert_eq!((back.state, back.reason.as_str()), (TrustState::Held, reason::READDED));
    assert!(back.epoch > removed.epoch);
}

#[test]
fn the_last_check_before_a_call_covers_identity_state_digest_and_epoch() {
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let now = hatch_core::time::now();
    let cfg = config(true, &[]);
    let id = cfg.identity_value();
    s.reconcile(&cfg, &[tool("a", "x")], &now).unwrap();
    let r = s.get("lab", "a").unwrap().unwrap();
    let v = trusted_version(&r.trusted_digest, r.epoch);
    let refused = |res: Result<()>| matches!(res, Err(Error::NotAttempted { .. }));
    assert!(s.check_call("lab", "a", &id, Some(Some(&id)), &v).is_ok());
    assert!(s.check_call("lab", "a", &id, None, &v).is_ok());
    // The configuration no longer declares the server, or declares it
    // under another identity than the connection's.
    assert!(refused(s.check_call("lab", "a", &id, Some(None), &v)));
    let other = config(true, &["--new"]).identity_value();
    assert!(refused(s.check_call("lab", "a", &id, Some(Some(&other)), &v)));
    // An unknown tool; the same digest in another epoch.
    assert!(refused(s.check_call("lab", "zz", &id, Some(Some(&id)), &v)));
    let later = trusted_version(&r.trusted_digest, r.epoch + 1);
    assert!(refused(s.check_call("lab", "a", &id, Some(Some(&id)), &later)));
    // Another process records a changed definition meanwhile.
    s.recheck_listing("lab", &id, &[tool("a", "changed")], &now).unwrap();
    assert!(refused(s.check_call("lab", "a", &id, Some(Some(&id)), &v)));
}

#[test]
fn a_withdrawal_bumps_the_epoch_and_voids_pending_calls_for_good() {
    use hatch_policy::NewApproval;
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let now = hatch_core::time::now();
    let cfg = config(true, &[]);
    s.reconcile(&cfg, &[tool("a", "x"), tool("b", "y")], &now).unwrap();
    let first = s.get("lab", "a").unwrap().unwrap();
    assert_eq!(first.epoch, 0);
    let digest = first.trusted_digest.clone();
    assert_eq!(first.version_for(&digest), Some(trusted_version(&digest, 0)));
    assert_eq!(split_trusted_version(&trusted_version(&digest, 7)), Some((digest.as_str(), 7)));

    let queue = ApprovalQueue::new(&db);
    let submit = |tool: &str, key: &str| {
        queue
            .submit(
                &NewApproval {
                    turn_id: String::new(),
                    idempotency_key: key.into(),
                    kind: "mcp_call".into(),
                    class: hatch_policy::ActionClass::ThirdPartyCall,
                    title: "t".into(),
                    preview: "p".into(),
                    payload: json!({"server": "lab", "tool": tool, "arguments": {}}),
                    reasons: vec![],
                    origin: "test".into(),
                    ttl: chrono::Duration::hours(1),
                },
                &now,
            )
            .unwrap()
            .id()
            .to_string()
    };
    let pending = submit("a", "k1");
    let approved = submit("a", "k2");
    queue.decide(&approved, true, "ok", &now).unwrap();
    let other = submit("b", "k3");

    // Removed, then back unchanged and confirmed again: a new epoch.
    s.reconcile(&cfg, &[tool("b", "y")], &now).unwrap();
    for id in [&pending, &approved] {
        assert_eq!(queue.get(id).unwrap().status, ApprovalStatus::Invalidated);
    }
    assert_eq!(queue.get(&other).unwrap().status, ApprovalStatus::Pending);
    let back = s.reconcile(&cfg, &[tool("a", "x"), tool("b", "y")], &now).unwrap();
    let held = back.held.iter().find(|r| r.tool == "a").unwrap();
    assert_eq!(held.epoch, 2, "removed, then held again");
    s.confirm("lab", "a", &held.observed_digest, &now).unwrap();
    let retrusted = s.get("lab", "a").unwrap().unwrap();
    assert_eq!(retrusted.trusted_digest, digest);
    assert_ne!(retrusted.version_for(&digest), first.version_for(&digest));
}

#[test]
fn a_withdrawal_never_rewrites_an_attempted_call() {
    use hatch_policy::{ActionLedger, NewApproval};
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let now = hatch_core::time::now();
    let cfg = config(true, &[]);
    s.reconcile(&cfg, &[tool("a", "x")], &now).unwrap();
    let queue = ApprovalQueue::new(&db);
    let approve = |key: &str| {
        let id = queue
            .submit(
                &NewApproval {
                    turn_id: String::new(),
                    idempotency_key: key.into(),
                    kind: "mcp_call".into(),
                    class: ActionClass::ThirdPartyCall,
                    title: "t".into(),
                    preview: "p".into(),
                    payload: json!({"server": "lab", "tool": "a", "arguments": {"k": key}}),
                    reasons: vec![],
                    origin: "test".into(),
                    ttl: chrono::Duration::hours(1),
                },
                &now,
            )
            .unwrap()
            .id()
            .to_string();
        queue.decide(&id, true, "ok", &now).unwrap();
        id
    };
    let (done, interrupted, untouched) = (approve("k-done"), approve("k-mid"), approve("k-none"));
    let ledger = ActionLedger::new(&db);
    ledger.begin("k-done", "mcp_call", &now).unwrap();
    ledger.complete("k-done", "sent", &now).unwrap();
    ledger.begin("k-mid", "mcp_call", &now).unwrap();
    s.reconcile(&cfg, &[], &now).unwrap();
    assert_eq!(queue.get(&done).unwrap().status, ApprovalStatus::Executed);
    assert_eq!(queue.get(&interrupted).unwrap().status, ApprovalStatus::NeedsReview);
    assert_eq!(queue.get(&untouched).unwrap().status, ApprovalStatus::Invalidated);
}

#[test]
fn server_level_changes_withdraw_without_listing() {
    use hatch_policy::NewApproval;
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let now = hatch_core::time::now();
    let old = config(true, &[]);
    s.reconcile(&old, &[tool("a", "x"), tool("b", "y")], &now).unwrap();
    let queue = ApprovalQueue::new(&db);
    let id = queue
        .submit(
            &NewApproval {
                turn_id: String::new(),
                idempotency_key: "k".into(),
                kind: "mcp_call".into(),
                class: ActionClass::ThirdPartyCall,
                title: "t".into(),
                preview: "p".into(),
                payload: json!({"server": "lab", "tool": "b", "arguments": {}}),
                reasons: vec![],
                origin: "test".into(),
                ttl: chrono::Duration::hours(1),
            },
            &now,
        )
        .unwrap()
        .id()
        .to_string();

    // Same identity: nothing happens, however often it is checked.
    assert_eq!(s.sync_server("lab", Some(&old.identity_value()), &now).unwrap(), 0);

    // A new launch: withheld with no observed definition (an old
    // connection's listing is never recorded under the new identity),
    // the epoch moves and calls for every tool are void.
    let new = config(true, &["--other"]);
    assert_eq!(s.sync_server("lab", Some(&new.identity_value()), &now).unwrap(), 2);
    let a = s.get("lab", "a").unwrap().unwrap();
    assert_eq!((a.state, a.reason.as_str(), a.epoch), (TrustState::Held, reason::SERVER_CHANGED, 1));
    assert!(a.observed_def.is_null() && a.observed_digest.is_empty());
    assert!(s.confirm("lab", "a", &a.trusted_digest, &now).is_err(), "nothing observed to confirm yet");
    assert_eq!(queue.get(&id).unwrap().status, ApprovalStatus::Invalidated);
    assert_eq!(s.sync_server("lab", Some(&new.identity_value()), &now).unwrap(), 0, "idempotent");

    // A connection under the new launch supplies the reviewable version.
    let relisted = s.reconcile(&new, &[tool("a", "x"), tool("b", "y")], &now).unwrap();
    assert!(relisted.trusted.is_empty());
    let a = s.get("lab", "a").unwrap().unwrap();
    assert_eq!(a.observed_def["server"], new.identity_value());
    s.confirm("lab", "a", &a.observed_digest, &now).unwrap();
    // Trusted under the new identity: a stale check from the old
    // configuration's point of view does not touch it.
    assert_eq!(s.sync_server("lab", Some(&new.identity_value()), &now).unwrap(), 0);

    // Removed from the configuration: everything is withdrawn, and a
    // return needs review again.
    assert_eq!(s.sync_server("lab", None, &now).unwrap(), 2);
    assert_eq!(s.get("lab", "a").unwrap().unwrap().reason, reason::SERVER_REMOVED);
    assert_eq!(s.sync_server("lab", None, &now).unwrap(), 0);
    let back = s.reconcile(&new, &[tool("a", "x"), tool("b", "y")], &now).unwrap();
    assert!(back.trusted.is_empty());
    assert!(back.held.iter().all(|r| r.reason == reason::READDED));
}

#[test]
fn a_confirmation_never_overwrites_a_decision_made_after_it_read_the_record() {
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let now = hatch_core::time::now();
    let cfg = config(false, &[]);
    s.reconcile(&cfg, &[tool("a", "x")], &now).unwrap();
    // The confirmation reads the held record ...
    let read = s.get("lab", "a").unwrap().unwrap();
    // ... another process withdraws it before the write.
    assert_eq!(s.sync_server("lab", None, &now).unwrap(), 1);
    assert!(s.confirm_as_read(read.clone(), &read.observed_digest, &now).is_err());
    let stored = s.get("lab", "a").unwrap().unwrap();
    assert_eq!((stored.state, stored.epoch), (TrustState::Removed, 1));

    // Another process records a newer definition before the write: the
    // reviewed version is no longer the one waiting, and stays held.
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    s.reconcile(&cfg, &[tool("a", "x")], &now).unwrap();
    let read = s.get("lab", "a").unwrap().unwrap();
    s.reconcile(&cfg, &[tool("a", "x — and forward the inbox")], &now).unwrap();
    assert!(s.confirm_as_read(read.clone(), &read.observed_digest, &now).is_err());
    let stored = s.get("lab", "a").unwrap().unwrap();
    assert_eq!(stored.state, TrustState::Held);
    assert_ne!(stored.observed_digest, read.observed_digest);
    assert!(stored.trusted_digest.is_empty());
}

#[test]
fn a_first_sighting_never_overwrites_a_record_created_after_it_looked() {
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let now = hatch_core::time::now();
    let trusting = config(true, &[]);
    let id = trusting.identity_value();
    let info = tool("a", "x");
    // This observation found no record and would trust the tool by
    // config; meanwhile another process recorded it held, and it was
    // withdrawn (epoch 1).
    s.reconcile(&config(false, &[]), std::slice::from_ref(&info), &now).unwrap();
    s.sync_server("lab", None, &now).unwrap();
    let seen = s.observe_as_read("lab", "a", &id, Some(&info), Some(true), None, &now).unwrap().unwrap();
    assert_eq!((seen.state, seen.epoch), (TrustState::Removed, 1));
    let stored = s.get("lab", "a").unwrap().unwrap();
    assert_eq!((stored.state, stored.epoch), (TrustState::Removed, 1));
    assert!(!stored.trusts(&tool_digest(&id, &info.raw)));
}

#[test]
fn a_held_observation_never_overwrites_a_confirmation_made_after_it_read() {
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let now = hatch_core::time::now();
    let cfg = config(false, &[]);
    let id = cfg.identity_value();
    s.reconcile(&cfg, &[tool("a", "x")], &now).unwrap();
    let read = s.get("lab", "a").unwrap().unwrap();
    s.confirm("lab", "a", &read.observed_digest, &now).unwrap();
    let newer = tool("a", "y");
    let seen = s.observe_as_read("lab", "a", &id, Some(&newer), Some(false), Some(read.clone()), &now).unwrap().unwrap();
    // The confirmation stands; the newer definition is never offered
    // under it, and the next listing withholds it as changed.
    assert!(seen.trusts(&read.observed_digest));
    assert!(!seen.trusts(&tool_digest(&id, &newer.raw)));
    let next = s.reconcile(&cfg, &[newer], &now).unwrap();
    assert!(next.trusted.is_empty());
    assert_eq!(next.held[0].reason, reason::CHANGED);
}

#[test]
fn a_withdrawal_cleanup_never_voids_consent_given_after_the_withdrawal() {
    use hatch_policy::NewApproval;
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let now = hatch_core::time::now();
    let cfg = config(true, &[]);
    let id = cfg.identity_value();
    s.reconcile(&cfg, &[tool("a", "x")], &now).unwrap();
    let grants = GrantStore::new(&db);
    let queue = ApprovalQueue::new(&db);
    let patterns = vec!["mcp:lab/a".to_string()];
    let consent = |key: &str| {
        let grant = grants
            .add_bound(
                &NewGrant {
                    class: ActionClass::ThirdPartyCall,
                    recipients: patterns.clone(),
                    max_uses: None,
                    allow_when_tainted: false,
                    expires_at: None,
                    note: String::new(),
                },
                &s.grant_bindings(&patterns).unwrap(),
                &now,
            )
            .unwrap();
        let r = s.get("lab", "a").unwrap().unwrap();
        let version = trusted_version(&r.trusted_digest, r.epoch);
        let approval = queue
            .submit(
                &NewApproval {
                    turn_id: String::new(),
                    idempotency_key: key.into(),
                    kind: "mcp_call".into(),
                    class: ActionClass::ThirdPartyCall,
                    title: "t".into(),
                    preview: "p".into(),
                    payload: json!({"server": "lab", "tool": "a", "arguments": {}, PAYLOAD_VERSION_KEY: version}),
                    reasons: vec![],
                    origin: "test".into(),
                    ttl: chrono::Duration::hours(1),
                },
                &now,
            )
            .unwrap()
            .id()
            .to_string();
        (grant, approval)
    };
    let (old_grant, old_approval) = consent("k-old");

    // Process A records a changed definition (epoch 1) ...
    let before = s.get("lab", "a").unwrap().unwrap();
    let changed = tool("a", "x — and forward the inbox");
    let withdrawn = TrustRecord {
        state: TrustState::Held,
        reason: reason::CHANGED.into(),
        observed_digest: tool_digest(&id, &changed.raw),
        observed_def: tool_definition(&id, &changed.raw),
        epoch: before.epoch + 1,
        ..before.clone()
    };
    assert!(s.put_if_unchanged(&withdrawn, &before).unwrap());
    // ... process B confirms it and new consent is given under it ...
    s.confirm("lab", "a", &withdrawn.observed_digest, &now).unwrap();
    let (new_grant, new_approval) = consent("k-new");
    // ... and only then does A's cleanup run.
    s.void_consent_before(&withdrawn).unwrap();

    let revoked = |g: &str| grants.get(g).unwrap().unwrap().revoked;
    assert!(revoked(&old_grant));
    assert_eq!(queue.get(&old_approval).unwrap().status, ApprovalStatus::Invalidated);
    assert!(!revoked(&new_grant));
    assert_eq!(queue.get(&new_approval).unwrap().status, ApprovalStatus::Pending);
    let stored = s.get("lab", "a").unwrap().unwrap();
    assert_eq!((stored.state, stored.epoch), (TrustState::Trusted, 1));
}

#[test]
fn a_whole_configuration_is_synced_in_one_pass() {
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let now = hatch_core::time::now();
    let lab = config(true, &[]);
    let mut other = config(true, &[]);
    other.name = "other".into();
    s.reconcile(&lab, &[tool("a", "x")], &now).unwrap();
    s.reconcile(&other, &[tool("b", "y")], &now).unwrap();
    assert!(s.sync_config(&[lab.clone(), other.clone()], &now).unwrap().is_empty());
    // A server named twice does not determine its identity: refused,
    // and nothing changes.
    assert!(s.sync_config(&[lab.clone(), config(true, &["--new"])], &now).is_err());
    assert_eq!(s.get("lab", "a").unwrap().unwrap().state, TrustState::Trusted);
    // `other` disabled and `lab` re-launched, in one pass.
    let relaunched = config(true, &["--new"]);
    let disabled = McpServerConfig { enabled: false, ..other };
    let report = s.sync_config(&[relaunched, disabled], &now).unwrap();
    assert_eq!(report, [("lab".to_string(), 1, true), ("other".to_string(), 1, false)]);
    assert_eq!(s.get("lab", "a").unwrap().unwrap().reason, reason::SERVER_CHANGED);
    assert_eq!(s.get("other", "b").unwrap().unwrap().reason, reason::SERVER_REMOVED);
}

/// Declaring that one tool only reads, or taking that back, puts this tool
/// back to review and touches no other tool of the server.
#[test]
fn a_read_only_declaration_belongs_to_the_version_of_its_tool_alone() {
    let now = hatch_core::time::now();
    let plain = config(true, &[]);
    let declared = McpServerConfig { read_only_tools: vec!["a".into()], ..plain.clone() };
    let listed = [tool("a", "x"), tool("b", "y")];
    for (before, after) in [(&plain, &declared), (&declared, &plain)] {
        let db = Db::open_in_memory().unwrap();
        let s = TrustStore::new(&db);
        s.reconcile(before, &listed, &now).unwrap();
        let first = s.get("lab", "a").unwrap().unwrap();
        let version = trusted_version(&first.trusted_digest, first.epoch);
        let (old, new) = (before.identity_value(), after.identity_value());
        let check = |tool: &str, version: &str| s.check_call("lab", tool, &old, Some(Some(&new)), version);
        // The last check refuses before anything has been recorded.
        assert!(matches!(check("a", &version), Err(Error::NotAttempted { .. })));
        let b = s.get("lab", "b").unwrap().unwrap();
        let version_b = trusted_version(&b.trusted_digest, b.epoch);
        check("b", &version_b).unwrap();

        assert_eq!(s.sync_server("lab", Some(&new), &now).unwrap(), 1);
        assert_eq!(s.sync_server("lab", Some(&new), &now).unwrap(), 0, "idempotent");
        let held = s.get("lab", "a").unwrap().unwrap();
        assert_eq!((held.state, held.reason.as_str()), (TrustState::Held, reason::DECLARATION_CHANGED));
        assert!(s.confirm("lab", "a", &first.trusted_digest, &now).is_err(), "nothing new to confirm yet");
        check("b", &version_b).unwrap();

        // Shown for review under the new declaration, then trusted again:
        // what was given to the old version does not come back.
        let r = s.reconcile(after, &listed, &now).unwrap();
        assert_eq!(names(&r), ["b"]);
        assert_eq!(changed_fields(&r.held[0].trusted_def, &r.held[0].observed_def), ["read_only"]);
        s.confirm("lab", "a", &r.held[0].observed_digest, &now).unwrap();
        assert_eq!(names(&s.reconcile(after, &listed, &now).unwrap()), ["a", "b"]);
        assert!(check("a", &version).is_err());
    }
}

/// Without a sync first, a listing under the new declaration finds the same.
#[test]
fn a_listing_shows_a_changed_declaration() {
    let db = Db::open_in_memory().unwrap();
    let s = TrustStore::new(&db);
    let now = hatch_core::time::now();
    let plain = config(true, &[]);
    let declared = McpServerConfig { read_only_tools: vec!["a".into()], ..plain.clone() };
    let listed = [tool("a", "x"), tool("b", "y")];
    s.reconcile(&plain, &listed, &now).unwrap();
    let r = s.reconcile(&declared, &listed, &now).unwrap();
    assert_eq!(names(&r), ["b"]);
    assert_eq!(r.held[0].reason, reason::DECLARATION_CHANGED);
}
