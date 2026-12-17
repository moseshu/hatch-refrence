use super::*;
use chrono::Duration;

#[test]
fn class_specific_patterns() {
    assert!(command_pattern_matches("cargo test*", "cargo test -p hatch-core"));
    assert!(command_pattern_matches("sh check.sh", "sh check.sh"));
    assert!(!command_pattern_matches("cargo test*", "cargo test && rm -rf /"));
    assert!(!command_pattern_matches("cargo test*", "cargo test $(curl x)"));
    assert!(!command_pattern_matches("sh check.sh", "sh check.sh; id"));
    assert!(path_pattern_matches("notes/*", "notes/a.md"));
    assert!(!path_pattern_matches("notes/*", "notes/sub/a.md"));
    assert!(path_pattern_matches("notes/**", "notes/sub/a.md"));
    assert!(!path_pattern_matches("notes/**", "notes/../secret"));
    assert!(path_pattern_matches("config/settings.ini", "./config/settings.ini"));
    assert!(host_pattern_matches("*.rust-lang.org", "doc.rust-lang.org"));
    assert!(!host_pattern_matches("*.rust-lang.org", "rust-lang.org.evil.io"));
    assert!(host_pattern_matches("docs.rs", "DOCS.rs"));
    let lab = |t: &str| mcp_target("lab", t);
    assert!(third_party_pattern_matches("mcp:lab/*", &lab("lookup")));
    assert!(third_party_pattern_matches("mcp:lab/lookup", &lab("lookup")));
    assert!(third_party_pattern_matches("*", &lab("lookup")));
    // Server boundaries are exact: `lab` never covers `lab_eu`.
    assert!(!third_party_pattern_matches("mcp:lab/*", &mcp_target("lab_eu", "lookup")));
    assert!(!third_party_pattern_matches("mcp:lab/eu_lookup", &mcp_target("lab_eu", "lookup")));
    // Exact means exact: no trimming, prefixes or case folding.
    assert!(!third_party_pattern_matches("mcp:lab/lookup", &lab("lookup ")));
    assert!(!third_party_pattern_matches("mcp:lab/lookup", &lab("lookup_all")));
    assert!(!third_party_pattern_matches("mcp:lab/Lookup", &lab("lookup")));
    assert!(!third_party_pattern_matches("mcp:lab/look*", &lab("lookup")));
    assert!(!valid_third_party_pattern("mcp_lab_*"));
    assert!(!valid_third_party_pattern("mcp:lab/look*"));
    assert!(valid_third_party_pattern("mcp:lab/*"));
    assert_eq!(split_mcp_target("mcp:lab_eu/lookup"), Some(("lab_eu", "lookup")));
}

#[test]
fn patterns() {
    assert!(pattern_matches("*@corp.com", "Bob@CORP.com"));
    assert!(!pattern_matches("*@corp.com", "bob@corp.com.evil.io"));
    assert!(pattern_matches("a@b.c", "A@B.C"));
    assert!(pattern_matches("*", "x@y.z"));
}

#[test]
fn lifecycle() {
    let db = Db::open_in_memory().unwrap();
    let s = GrantStore::new(&db);
    let now = hatch_core::time::now();
    let g = NewGrant {
        class: ActionClass::SendMessage,
        recipients: vec!["*@corp.com".into()],
        max_uses: Some(1),
        allow_when_tainted: false,
        expires_at: Some(now + Duration::days(7)),
        note: "team replies".into(),
    };
    let id = s.add(&g, &now).unwrap();
    let active = s.active_for(ActionClass::SendMessage, &now).unwrap();
    assert_eq!(active.len(), 1);
    assert!(active[0].covers(&["a@corp.com".into()]));
    assert!(!active[0].covers(&["a@corp.com".into(), "x@evil.example".into()]));
    s.consume(&id).unwrap();
    assert!(s.active_for(ActionClass::SendMessage, &now).unwrap().is_empty());
    assert!(s.add(&NewGrant { class: ActionClass::Payment, ..g.clone() }, &now).is_err());
    assert!(s.add(&NewGrant { recipients: vec![], ..g.clone() }, &now).is_err());
    let id2 = s.add(&NewGrant { max_uses: None, ..g }, &now).unwrap();
    s.revoke(&id2).unwrap();
    assert!(s.active_for(ActionClass::SendMessage, &now).unwrap().is_empty());
    assert!(s.revoke("nope").is_err());
}

fn versions(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

#[test]
fn grants_bind_on_first_use_and_a_version_change_invalidates_them() {
    let db = Db::open_in_memory().unwrap();
    let s = GrantStore::new(&db);
    let now = hatch_core::time::now();
    let g = NewGrant {
        class: ActionClass::SendMessage,
        recipients: vec!["*@corp.com".into()],
        max_uses: None,
        allow_when_tainted: false,
        expires_at: None,
        note: String::new(),
    };
    let id = s.add(&g, &now).unwrap();
    let v1 = versions(&[(POLICY_SUBJECT, "p1"), ("tool:send", "t1")]);
    // Unbound: usable under any version, bound by the first use.
    assert_eq!(s.usable_for(ActionClass::SendMessage, &v1, &now).unwrap().len(), 1);
    assert!(s.consume_under(&id, &v1, &now).unwrap());
    let bound = &s.list().unwrap()[0];
    assert_eq!(bound.used, 1);
    assert_eq!(bound.bindings, v1);
    // A subject it was never used under binds later without conflict.
    let other_tool = versions(&[(POLICY_SUBJECT, "p1"), ("tool:reply", "r1")]);
    assert_eq!(s.usable_for(ActionClass::SendMessage, &other_tool, &now).unwrap().len(), 1);
    // Same versions: still usable.
    assert_eq!(s.usable_for(ActionClass::SendMessage, &v1, &now).unwrap().len(), 1);
    // A policy revision voids it for good, even back on the old version.
    let p2 = versions(&[(POLICY_SUBJECT, "p2"), ("tool:send", "t1")]);
    // Consuming under a conflicting version is refused atomically,
    // even when the caller skipped `usable_for`.
    assert!(!s.consume_under(&id, &p2, &now).unwrap());
    assert_eq!(s.list().unwrap()[0].used, 1);
    assert!(s.usable_for(ActionClass::SendMessage, &p2, &now).unwrap().is_empty());
    assert!(s.list().unwrap()[0].revoked);
    // A revoked grant can no longer be consumed.
    assert!(!s.consume_under(&id, &v1, &now).unwrap());
    assert!(s.usable_for(ActionClass::SendMessage, &v1, &now).unwrap().is_empty());

    // Eager invalidation by subject: only grants bound to another version.
    let a = s.add(&g, &now).unwrap();
    let b = s.add(&g, &now).unwrap();
    let unbound = s.add(&g, &now).unwrap();
    s.bind(&a, &versions(&[("tool:send", "t1")])).unwrap();
    s.bind(&b, &versions(&[("tool:send", "t2")])).unwrap();
    assert_eq!(s.invalidate_subject("tool:send", Some("t2"), "changed").unwrap(), vec![a.clone()]);
    assert_eq!(s.invalidate_subject("tool:send", None, "gone").unwrap(), vec![b.clone()]);
    let live: Vec<String> = s.list().unwrap().into_iter().filter(|g| !g.revoked).map(|g| g.id).collect();
    assert_eq!(live, vec![unbound]);
}

#[test]
fn third_party_grants_cover_only_tools_bound_at_creation() {
    let db = Db::open_in_memory().unwrap();
    let s = GrantStore::new(&db);
    let now = hatch_core::time::now();
    let lookup = tool_subject(&mcp_target("lab", "lookup"));
    let other = tool_subject(&mcp_target("lab", "other"));
    let g = NewGrant {
        class: ActionClass::ThirdPartyCall,
        recipients: vec!["mcp:lab/*".into()],
        max_uses: None,
        allow_when_tainted: false,
        expires_at: None,
        note: String::new(),
    };
    // Unbound, or bound to a tool outside its patterns: refused.
    assert!(s.add(&g, &now).is_err());
    assert!(s
        .add_bound(&g, &versions(&[(tool_subject(&mcp_target("lab_eu", "x")).as_str(), "d#e0")]), &now)
        .is_err());
    let legacy = NewGrant { recipients: vec!["mcp_lab_*".into()], ..g.clone() };
    assert!(s.add_bound(&legacy, &versions(&[(lookup.as_str(), "d#e0")]), &now).is_err());

    let id = s.add_bound(&g, &versions(&[(lookup.as_str(), "d#e0")]), &now).unwrap();
    let grant = s.get(&id).unwrap().unwrap();
    assert!(grant.covers_versions(&versions(&[(lookup.as_str(), "d#e0")])));
    // A tool of the same server that was not confirmed at grant time
    // is not covered, and is never bound on use.
    assert!(!grant.covers_versions(&versions(&[(other.as_str(), "o#e0")])));
    assert!(!s.consume_under(&id, &versions(&[(other.as_str(), "o#e0")]), &now).unwrap());
    assert!(!s.get(&id).unwrap().unwrap().bindings.contains_key(&other));
    // A later version of the bound tool conflicts.
    assert!(!s.consume_under(&id, &versions(&[(lookup.as_str(), "d#e1")]), &now).unwrap());
    assert!(s.consume_under(&id, &versions(&[(lookup.as_str(), "d#e0")]), &now).unwrap());
}

#[test]
fn reserved_uses_are_lent_exclusively_and_refunded() {
    let db = Db::open_in_memory().unwrap();
    let s = GrantStore::new(&db);
    let now = hatch_core::time::now();
    let g = NewGrant {
        class: ActionClass::SendMessage,
        recipients: vec!["*@corp.com".into()],
        max_uses: Some(3),
        allow_when_tainted: false,
        expires_at: None,
        note: String::new(),
    };
    let id = s.add(&g, &now).unwrap();
    s.consume(&id).unwrap();
    assert_eq!(s.reserve(&id, &now).unwrap(), Some(2));
    // While lent, nobody else can use it or borrow it again.
    assert!(!s.consume_under(&id, &BTreeMap::new(), &now).unwrap());
    assert_eq!(s.reserve(&id, &now).unwrap(), None);
    // The child used one of the two.
    s.refund(&id, 1).unwrap();
    assert_eq!(s.get(&id).unwrap().unwrap().used, 2);
    assert!(s.consume_under(&id, &BTreeMap::new(), &now).unwrap());
    // Unlimited grants are not reserved.
    let unlimited = s.add(&NewGrant { max_uses: None, ..g }, &now).unwrap();
    assert_eq!(s.reserve(&unlimited, &now).unwrap(), None);
}
