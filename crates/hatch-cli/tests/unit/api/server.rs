use super::*;

#[test]
fn prune_drops_only_expired_windows() {
    let now = Instant::now();
    let stale = now - Duration::from_secs(2);
    let mut limits: HashMap<IpAddr, (Instant, u32)> = HashMap::new();
    limits.insert("10.0.0.1".parse().unwrap(), (stale, 5));
    limits.insert("10.0.0.2".parse().unwrap(), (now, 3));
    prune_expired_windows(&mut limits, now);
    assert_eq!(limits.len(), 1);
    assert!(limits.contains_key(&"10.0.0.2".parse::<IpAddr>().unwrap()));
}
