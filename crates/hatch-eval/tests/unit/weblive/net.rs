use super::*;

#[test]
fn hosts_and_matching() {
    assert_eq!(host_of("https://www.SQLite.org/limits.html#max").as_deref(), Some("www.sqlite.org"));
    assert_eq!(host_of("https://pypi.org:443/pypi/x/json").as_deref(), Some("pypi.org"));
    assert_eq!(host_of("not a url"), None);
    assert!(host_matches("www.sqlite.org", "sqlite.org"));
    assert!(host_matches("blog.rust-lang.org", "blog.rust-lang.org"));
    assert!(!host_matches("rust-lang.org", "blog.rust-lang.org"));
    assert!(!host_matches("evilsqlite.org", "sqlite.org"));
}

#[test]
fn fetch_head_parses_executor_output() {
    let (u, s) = fetch_head("URL: https://a.example/x\nHTTP 200，text/html\n\nbody");
    assert_eq!(u.as_deref(), Some("https://a.example/x"));
    assert_eq!(s, Some(200));
}
