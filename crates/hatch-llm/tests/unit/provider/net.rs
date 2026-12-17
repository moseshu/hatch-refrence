use super::*;

#[test]
fn same_key_reuses_one_cached_agent() {
    // A timeout no other test uses, so parallel tests cannot
    // pollute the count.
    let t = AgentTimeout::Overall(Duration::from_secs(12345));
    let url = "http://127.0.0.1:9/x";
    assert_eq!(cached_count_for(t), 0);
    let _a1 = cached_agent(url, t, Some(0)).unwrap();
    assert_eq!(cached_count_for(t), 1);
    let _a2 = cached_agent(url, t, Some(0)).unwrap();
    assert_eq!(cached_count_for(t), 1, "second call must reuse, not rebuild");
    // A different redirect policy is a different agent.
    let _a3 = cached_agent(url, t, Some(5)).unwrap();
    assert_eq!(cached_count_for(t), 2);
}

#[test]
fn host_extraction() {
    assert_eq!(url_host("https://api.example.com/v1/chat").as_deref(), Some("api.example.com"));
    assert_eq!(url_host("http://User:pw@Host.Example:8080/x").as_deref(), Some("host.example"));
    assert_eq!(url_host("http://[::1]:9000/").as_deref(), Some("::1"));
    assert_eq!(url_host("not a url"), None);
}

#[test]
fn no_proxy_matching() {
    let np = "localhost,127.0.0.1, .internal.example ,*.svc.local,api.anthropic.com";
    assert!(bypasses("localhost", np));
    assert!(bypasses("127.0.0.1", np));
    assert!(bypasses("a.internal.example", np));
    assert!(bypasses("internal.example", np));
    assert!(bypasses("x.svc.local", np));
    assert!(!bypasses("api.deepseek.com", np));
    assert!(!bypasses("evilanthropic.com", np));
    assert!(bypasses("anything", "*"));
}

fn cached_count_for(timeout: AgentTimeout) -> usize {
    let cache = AGENTS.get_or_init(|| Mutex::new(HashMap::new()));
    cache.lock().expect("agent cache poisoned").keys().filter(|k| k.1 == timeout).count()
}
