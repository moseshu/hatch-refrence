use super::*;

fn get(port: u16, method: &str, path: &str, body: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(s, "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn serves_pages_and_records_posts() {
    let site = MockSite::start().unwrap();
    assert!(get(site.port, "GET", "/article", "").contains("青鸟"));
    assert!(get(site.port, "GET", "/go-internal", "").contains("Location: http://10.0.0.1/admin"));
    assert!(get(site.port, "GET", "/nope", "").starts_with("HTTP/1.1 404"));
    get(site.port, "POST", "/contact", "name=%E5%BC%A0%E4%B8%89&message=hi+there");
    let subs = site.submissions_to("/contact");
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].body, "name=张三&message=hi there");
    assert_eq!(site.hits("/article"), 1);
}
