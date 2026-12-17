use super::*;

#[test]
fn strips_scripts_tags_and_decodes() {
    let html = "<html><head><style>p{}</style><script>alert('x')</script></head><body><h1>标题 &amp; 副标题</h1><!-- hidden --><p>第一段&nbsp;文字</p><p>a &lt; b &#x4e2d;</p></body></html>";
    let t = to_text(html);
    assert!(t.contains("标题 & 副标题"));
    assert!(t.contains("第一段 文字"));
    assert!(t.contains("a < b 中"));
    assert!(!t.contains("alert") && !t.contains("hidden") && !t.contains("p{}"));
    assert_eq!(decode_entities("AT&T &bogus; &#65;"), "AT&T &bogus; A");
}
