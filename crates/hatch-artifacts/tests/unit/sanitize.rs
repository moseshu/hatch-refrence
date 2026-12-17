use super::*;
use crate::html_skip::RAW_TEXT_TAGS;

#[test]
fn sanitiser_strips_script_event_handlers_and_external_fetches() {
    let dirty = r##"<p onclick="steal()">你好</p><script>alert(1)</script><style>p{color:red}</style><a href="javascript:alert(1)">x</a><a href="https://evil.example/x">y</a><img src="https://evil.example/t.png" onerror="x()"><iframe src="https://evil.example"></iframe><a href="#sec">内链</a><a href="doc.md">相对</a><b>粗体</b>"##;
    let clean = sanitize_html(dirty);
    assert!(!clean.contains("<script") && !clean.contains("alert(1)"), "{clean}");
    assert!(!clean.contains("onclick") && !clean.contains("onerror"), "{clean}");
    assert!(!clean.contains("javascript:") && !clean.contains("evil.example"), "{clean}");
    assert!(!clean.contains("<style") && !clean.contains("color:red"), "{clean}");
    assert!(!clean.contains("<iframe"), "{clean}");
    assert!(clean.contains("你好"), "{clean}");
    assert!(clean.contains("<b>粗体</b>"), "{clean}");
    assert!(clean.contains("href=\"#sec\""), "{clean}");
    assert!(clean.contains("href=\"doc.md\""), "{clean}");
}

#[test]
fn sanitiser_keeps_safe_markup_and_escapes_text() {
    let clean = sanitize_html("<h1>标题</h1><p>1 < 2 &amp; 3 > 2</p><ul><li>一项</li></ul>");
    assert!(clean.contains("<h1>标题</h1>"), "{clean}");
    assert!(clean.contains("1 &lt; 2"), "{clean}");
    assert!(clean.contains("<li>一项</li>"), "{clean}");
    // Inline tags are dropped, while block wrappers retain boundaries.
    assert_eq!(sanitize_html("<mark>内容</mark>"), "内容");
    assert_eq!(sanitize_html("<section>内容</section>"), "<div>内容</div>");
    // Unclosed tag degrades to escaped text, never a live tag.
    assert!(!sanitize_html("<p 未闭合").contains("<p "));
}

#[test]
fn character_references_in_text_are_not_double_escaped() {
    assert_eq!(
        sanitize_html("<p>R&amp;D &lt;5% &nbsp;&mdash;&copy; &#20013;&#x4E2D;&#X4e2d; &nosuch;</p>"),
        "<p>R&amp;D &lt;5% &nbsp;&mdash;&copy; &#20013;&#x4E2D;&#X4e2d; &amp;nosuch;</p>"
    );
    // A bare or malformed '&' is still escaped.
    assert_eq!(
        sanitize_html("<p>R&D & co &#; &#x; &#xZZ; &1a; &;</p>"),
        "<p>R&amp;D &amp; co &amp;#; &amp;#x; &amp;#xZZ; &amp;1a; &amp;;</p>"
    );
    // An encoded tag stays text: the reference is kept, never decoded
    // into markup.
    assert_eq!(sanitize_html("<p>&lt;script&gt;x&lt;/script&gt;</p>"), "<p>&lt;script&gt;x&lt;/script&gt;</p>");
    // Attribute values keep full escaping (an encoded scheme must
    // not reach the browser decoded).
    assert_eq!(
        sanitize_html("<a href=\"javascript&#58;alert(1)\">x</a>"),
        "<a href=\"javascript&amp;#58;alert(1)\">x</a>"
    );
    // The retention extractor reads the same text on both sides.
    let raw = "<p>a &amp; b&nbsp;&mdash; <mark>c</mark></p>";
    assert_eq!(
        crate::text_extract::extract_flat_text(raw.as_bytes()),
        crate::text_extract::extract_flat_text(sanitize_html(raw).as_bytes())
    );
}

#[test]
fn terminates_references_before_removing_inline_tags() {
    assert_eq!(
        sanitize_html("<p>R&amp D &#65 &#x42 &not<mark>in;</mark> &#6<mark>5</mark></p>"),
        "<p>R&amp; D &#65; &#x42; &not;in; &#6;5</p>"
    );
}

#[test]
fn disallowed_void_tags_leave_following_content_intact() {
    for tag in [
        r#"<meta charset="UTF-8">"#,
        r#"<META name="viewport" content="width=device-width" />"#,
        r#"<link rel="stylesheet" href="theme.css">"#,
        r#"<base href="/docs/">"#,
        r#"<frame src="frame.html">"#,
        r#"<embed src="media.html">"#,
        r#"<input value="draft">"#,
    ] {
        let html = format!("{tag}<p>正文</p>");
        assert_eq!(sanitize_html(&html), "<p>正文</p>", "{tag}");
    }
}

#[test]
fn block_boundaries_survive_sanitising() {
    // Item 3 separates blocks at BLOCK_BOUNDARIES tags. Each must
    // survive sanitising, or the approved page has a boundary the
    // stored page lacks and a page that lost nothing fails item 3.
    for tag in crate::text_extract::BLOCK_BOUNDARIES {
        assert!(ALLOWED_TAGS.contains(tag), "{tag} is a block boundary but not allowlisted");
    }
    // Wrappers become div (itself a boundary) and must not collide
    // with the allowlist or the drop list.
    assert!(crate::text_extract::BLOCK_BOUNDARIES.contains(&"div"));
    for tag in BLOCK_WRAPPERS {
        assert!(!ALLOWED_TAGS.contains(tag), "{tag}");
        assert!(!DROP_CONTENT_TAGS.contains(tag), "{tag}");
    }
    // Raw-text tags are a subset of the drop list.
    for tag in RAW_TEXT_TAGS {
        assert!(DROP_CONTENT_TAGS.contains(tag), "{tag}");
    }
    // End to end: two blocks per kind stay two blocks after sanitising.
    for tag in crate::text_extract::BLOCK_BOUNDARIES.iter().chain(BLOCK_WRAPPERS) {
        let html = format!("<{tag}>甲</{tag}><{tag}>乙</{tag}>");
        let flat = |h: &str| crate::text_extract::extract_flat_text(h.as_bytes());
        assert_eq!(flat(&html), flat(&sanitize_html(&html)), "{tag}");
    }
}

#[test]
fn raw_text_elements_end_only_at_their_own_end_tag() {
    for tag in RAW_TEXT_TAGS {
        let html = format!("<{tag}>a <{tag}> b </{tag}x> c</{tag}><p>kept</p>");
        assert_eq!(sanitize_html(&html), "<p>kept</p>", "{tag}");
        assert_eq!(crate::text_extract::extract_flat_text(html.as_bytes()), "kept", "{tag}");
    }
}

#[test]
fn drop_list_is_shared_with_the_text_extractor() {
    // The drop list has one definition (text_extract.rs); both the
    // sanitiser and the extractor reference it. If the list ever
    // changes, this test fails until both behaviours are re-checked:
    // for every listed tag, the sanitiser must drop its content and
    // the extractor must skip it too.
    for tag in DROP_CONTENT_TAGS {
        let html = format!("<{tag}>gone</{tag}><p>kept</p>");
        let clean = sanitize_html(&html);
        assert!(!clean.contains("gone"), "{tag}: {clean}");
        assert!(clean.contains("kept"), "{tag}: {clean}");
        let seq = crate::text_extract::extract_text_sequence(html.as_bytes());
        assert_eq!(seq, vec!["kept"], "{tag}");
    }
    // And a tag outside the list keeps its content on both sides.
    assert_eq!(sanitize_html("<section>内容</section>"), "<div>内容</div>");
    assert_eq!(
        crate::text_extract::extract_text_sequence("<section>内容</section>".as_bytes()),
        vec!["内容"]
    );
}
