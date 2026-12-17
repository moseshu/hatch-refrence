use super::*;

fn texts(html: &str) -> Vec<String> {
    extract_text_sequence(html.as_bytes())
}

#[test]
fn drops_script_style_and_template_content() {
    let nodes = extract_text_nodes(b"<p>keep</p><script>var x = 1;</script><style>p{}</style><template><p>hidden</p></template><p>also keep</p>");
    assert_eq!(texts("<p>keep</p><script>var x = 1;</script><style>p{}</style><template><p>hidden</p></template><p>also keep</p>"), vec!["keep", "also keep"]);
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[0].path, vec!["p"]);
    assert_eq!(nodes[1].path, vec!["p"]);
}

#[test]
fn drops_button_and_svg_text_wholesale() {
    // Body text inside button/select/svg is skipped, so a checker
    // comparing against a manifest sees it as a missing paragraph.
    assert_eq!(texts("<p>real</p><button>点我</button><svg><text>图表字</text></svg><p>more</p>"), vec!["real", "more"]);
    assert_eq!(texts("<select><option>选我</option></select><p>after</p>"), vec!["after"]);
    // Nested dropped elements stay dropped.
    assert_eq!(texts("<p>ok</p><svg><g><text>deep</text></g></svg>"), vec!["ok"]);
}

#[test]
fn drops_all_shared_drop_tags() {
    for tag in DROP_CONTENT_TAGS {
        let html = format!("<{tag}>gone</{tag}><p>kept</p>");
        assert_eq!(texts(&html), vec!["kept"], "{tag}");
    }
    // Unclosed dropped element swallows the rest, like the sanitiser.
    assert_eq!(texts("<p>kept</p><script>never closed"), vec!["kept"]);
}

#[test]
fn decodes_character_entities() {
    assert_eq!(texts("<p>a &amp; b &lt; c &gt; d &quot;q&quot; &apos;s&apos;</p>"), vec!["a & b < c > d \"q\" 's'"]);
    assert_eq!(texts("<p>&#65;&#x42;&#x4e2d;</p>"), vec!["AB中"]);
    assert_eq!(texts("<p>&nbsp;sp&nbsp;&copy; &mdash; &hellip;</p>"), vec![" sp © — …"]);
    // Unknown entities stay literal; invalid code points become U+FFFD.
    assert_eq!(texts("<p>&nosuchentity; &amp</p>"), vec!["&nosuchentity; &"]);
    assert_eq!(texts("<p>&#0;&#xD800;</p>"), vec!["\u{FFFD}\u{FFFD}"]);
    assert_eq!(
        texts("<p>R&amp D &#65 &#x42 &#128 &notin; &notit; &NotEqualTilde;</p>"),
        vec!["R& D A B € ∉ ¬it; ≂\u{338}"]
    );
    // Entities decode before NFC: e + combining acute becomes é.
    assert_eq!(texts("<p>cafe&#769;</p>"), vec!["café"]);
}

#[test]
fn drops_comments_declarations_and_processing_instructions() {
    assert_eq!(
        texts("<!-- lead --><!DOCTYPE html><?xml version=\"1.0\"?><p>text</p><!-- tail -->"),
        vec!["text"]
    );
    assert_eq!(texts("<p>a<!-- mid -->b</p>"), vec!["a", "b"]);
}

#[test]
fn preserves_document_order_and_element_paths() {
    let nodes = extract_text_nodes("<html><body><h1>标题</h1><div><p>一 <b>二</b> 三</p><ul><li>甲</li><li>乙</li></ul></div></body></html>".as_bytes());
    let got: Vec<(Vec<&str>, &str)> = nodes
        .iter()
        .map(|n| (n.path.iter().map(String::as_str).collect(), n.text.as_str()))
        .collect();
    assert_eq!(
        got,
        vec![
            (vec!["html", "body", "h1"], "标题"),
            (vec!["html", "body", "div", "p"], "一 "),
            (vec!["html", "body", "div", "p", "b"], "二"),
            (vec!["html", "body", "div", "p"], " 三"),
            (vec!["html", "body", "div", "ul", "li"], "甲"),
            (vec!["html", "body", "div", "ul", "li"], "乙"),
        ]
    );
}

#[test]
fn folds_whitespace_and_skips_empty_runs() {
    assert_eq!(texts("<p>  a   \n\t  b  </p><p>   </p><p>c</p>"), vec![" a b ", "c"]);
    // A literal '<' that does not start a tag stays text.
    assert_eq!(texts("<p>1 < 2 and 3 > 1</p>"), vec!["1 < 2 and 3 > 1"]);
}

#[test]
fn nfc_composes_and_reorders() {
    assert_eq!(normalize_nfc("cafe\u{0301}"), "café");
    assert_eq!(normalize_nfc("café"), "café");
    // Hangul: L + V -> LV, LV + T -> LVT.
    assert_eq!(normalize_nfc("\u{1100}\u{1161}"), "\u{AC00}");
    assert_eq!(normalize_nfc("\u{1100}\u{1161}\u{11A8}"), "\u{AC01}");
    assert_eq!(normalize_nfc("\u{AC00}"), "\u{AC00}");
    // Combining marks reorder by canonical class before composing.
    assert_eq!(normalize_nfc("a\u{0300}\u{0301}"), "à\u{0301}");
    // Every table entry round-trips both ways.
    for (composed, decomp) in DECOMPOSITIONS {
        assert_eq!(normalize_nfc(decomp), composed.to_string(), "{composed:?} <- {decomp:?}");
        assert_eq!(normalize_nfc(&composed.to_string()), composed.to_string(), "{composed:?}");
    }
}

#[test]
fn flat_text_preserves_blocks_and_ignores_inline_splits() {
    let flat = |h: &str| extract_flat_text(h.as_bytes());
    // A run split by an inline tag reads the same as the merged run
    // the sanitiser leaves behind once it drops that tag.
    assert_eq!(flat("<p>价格 <mark>4600</mark> 元</p>"), "价格 4600 元");
    assert_eq!(flat("<p>价格 4600 元</p>"), "价格 4600 元");
    assert_eq!(flat("<p>见文献<sup>[3]</sup>。</p>"), flat("<p>见文献[3]。</p>"));
    assert_eq!(flat("<p>e<mark>\u{301}</mark></p>"), flat("<p>é</p>"));
    assert_eq!(flat("<p>甲<mark> </mark>乙</p>"), flat("<p>甲 乙</p>"));
    // Nonempty blocks remain distinct, including cells in the same row.
    assert_eq!(flat("<dt>甲</dt> <dd>乙</dd>"), "甲\n乙");
    assert_eq!(flat("<table><tr><td>10</td><td>20</td></tr></table>"), "10\n20");
    assert_ne!(flat("<p>10</p><p>20</p>"), flat("<p>10 20</p>"));
    // Spacing differences fold away; ends are trimmed.
    assert_eq!(flat("\n<p>  a\n\n b </p>\n"), "a b");
    // Lost, altered and reordered text all change the string.
    assert_ne!(flat("<p>一</p><p>二</p>"), flat("<p>一</p>"));
    assert_ne!(flat("<p>4600</p>"), flat("<p>4700</p>"));
    assert_ne!(flat("<p>一</p><p>二</p>"), flat("<p>二</p><p>一</p>"));
    // The node view is unchanged: whitespace-only runs stay out.
    assert_eq!(texts("<dt>甲</dt> <dd>乙</dd>"), vec!["甲", "乙"]);
}

#[test]
fn does_not_call_the_sanitiser() {
    // The sanitiser escapes text; the extractor returns it raw (then
    // NFC/folded). If the extractor ever routed through sanitise,
    // this would come back escaped.
    assert_eq!(texts("<p>1 < 2 & 3</p>"), vec!["1 < 2 & 3"]);
    // And style attributes / classes survive as nothing: only text.
    assert_eq!(texts("<p class=\"x\" style=\"color:red\">t</p>"), vec!["t"]);
}
