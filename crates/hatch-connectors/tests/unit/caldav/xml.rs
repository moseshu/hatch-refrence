use super::*;

const MULTI: &str = r#"<?xml version="1.0" encoding="utf-8" ?>
<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:response>
    <d:href>/cal/events/u1.ics</d:href>
    <d:propstat><d:prop>
      <d:getetag>"abc-1"</d:getetag>
      <c:calendar-data>BEGIN:VCALENDAR</c:calendar-data>
    </d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/cal/events/u2.ics</d:href>
    <d:status>HTTP/1.1 404 Not Found</d:status>
  </d:response>
  <d:sync-token>http://example.com/sync/42</d:sync-token>
</d:multistatus>"#;

#[test]
fn parses_multistatus_by_local_name() {
    let root = parse_xml(MULTI).unwrap();
    assert_eq!(root.local(), "multistatus");
    let responses = root.descendants("response");
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0].child_text("href").unwrap(), "/cal/events/u1.ics");
    assert_eq!(responses[0].descendant("getetag").unwrap().text, "\"abc-1\"");
    assert_eq!(responses[0].descendant("calendar-data").unwrap().text, "BEGIN:VCALENDAR");
    assert_eq!(responses[1].child_text("status").unwrap(), "HTTP/1.1 404 Not Found");
    assert_eq!(root.child_text("sync-token").unwrap(), "http://example.com/sync/42");
}

#[test]
fn entities_cdata_comments_and_self_closing() {
    let root = parse_xml(
        "<r><!-- hi --><a x=\"1 &amp; 2\"/><b><![CDATA[a<b>&amp;c]]></b><c>Tom &lt; Jerry &quot;x&quot; &#65;</c></r>",
    )
    .unwrap();
    assert_eq!(root.child("a").unwrap().attrs, vec![("x".to_string(), "1 & 2".to_string())]);
    assert_eq!(root.child_text("b").unwrap(), "a<b>&amp;c");
    assert_eq!(root.child_text("c").unwrap(), "Tom < Jerry \"x\" A");
}

#[test]
fn malformed_xml_is_an_error_not_empty_data() {
    for bad in [
        "",
        "not xml at all",
        "<r><a></r>",
        "<r><a>",
        "<r>junk</r> trailing",
        "<r>&bogus;</r>",
        "<r>&#xZZ;</r>",
        "<r><a b=1/></r>",
        "<r><!-- unclosed</r>",
    ] {
        assert!(parse_xml(bad).is_err(), "{bad:?} should fail");
    }
}
