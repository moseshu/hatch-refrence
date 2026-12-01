//! Shared HTML text extractor (builder spec v5.1 §3.2, shared with §5.1).
//!
//! Parses HTML with a small independent scanner; it never calls the
//! sanitiser, so the text-retention check (§5.1 item 3) is not circular
//! with the sanitisation it audits.
//!
//! Rules (spec §3.2):
//! * Skip: elements whose content the sanitiser drops
//!   ([`DROP_CONTENT_TAGS`] — the single definition, shared with
//!   `sanitize.rs`), comments, `<!…>` declarations and `<?…?>`
//!   processing instructions.
//! * Decode character entities, apply Unicode NFC, fold whitespace.
//! * Output: text nodes in document order, each with its element path.
//!   A node is one maximal run of character data inside one element, so
//!   block boundaries segment nodes. CSS visibility is NOT judged: text
//!   hidden by style is still extracted (hence "text nodes", not
//!   "visible text").
//! * Consequence: body text written into a `button`, `svg` or any other
//!   dropped element is skipped wholesale and shows up as a missing
//!   paragraph in the §3.2 checker — the machine-level enforcement of
//!   the §4 rule "body text stays out of those elements".
//!
//! NFC scope: this crate vendors no Unicode tables (no new
//! dependencies). Hangul composition is algorithmic and complete;
//! canonical reordering covers the common combining-mark blocks
//! (Latin/Greek/Cyrillic/Hebrew/Arabic/Syriac and the general
//! diacritical ranges); composition covers the common Latin-1 / Latin
//! Extended-A / Greek / Cyrillic single-mark pairs. Characters outside
//! that stay decomposed but are treated identically on both sides of a
//! comparison, so equality checks remain sound.

/// Non-void tags whose whole element, including its content, is
/// dropped — by the sanitiser and by this extractor alike. This is the
/// single definition; `sanitize.rs` references it. If the list ever
/// changes, the shared-list regression test in `sanitize.rs` must be
/// updated with it.
pub const DROP_CONTENT_TAGS: &[&str] = &[
    "script", "style", "iframe", "object", "form", "noscript", "template", "textarea", "select", "button",
    "frameset", "title", "svg", "math", "video", "audio", "canvas",
];

/// Void elements: no content, never pushed onto the element stack.
const VOID_ELEMENTS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr",
];

/// One run of character data, in document order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextNode {
    /// Ancestor element names (lowercase), outermost first, not
    /// including the node itself.
    pub path: Vec<String>,
    /// Entity-decoded, NFC-normalised, whitespace-folded text. Runs of
    /// whitespace fold to one space; leading/trailing single spaces are
    /// kept so joining nodes in order reproduces the original spacing.
    pub text: String,
}

/// Extract the text nodes of an HTML document (see the module docs).
/// Invalid UTF-8 bytes become U+FFFD. Whitespace-only runs are omitted.
pub fn extract_text_nodes(html: &[u8]) -> Vec<TextNode> {
    extract_runs(html).into_iter().filter(|n| !n.text.trim().is_empty()).collect()
}

/// Every run of character data, whitespace-only runs included. The
/// public views filter or join these.
fn extract_runs(html: &[u8]) -> Vec<TextNode> {
    let input = String::from_utf8_lossy(html);
    let bytes = input.as_bytes();
    let mut out: Vec<TextNode> = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'<' {
                i += 1;
            }
            buf.push_str(&input[start..i]);
            continue;
        }
        // A '<' only starts a tag when followed by a letter, '/', '!'
        // or '?'. Otherwise (e.g. "1 < 2") it is literal text.
        let next = bytes.get(i + 1).copied().unwrap_or(b' ');
        if !(next.is_ascii_alphabetic() || next == b'/' || next == b'!' || next == b'?') {
            buf.push('<');
            i += 1;
            continue;
        }
        // Comment.
        if input[i..].starts_with("<!--") {
            flush(&mut buf, &stack, &mut out);
            match input[i + 4..].find("-->") {
                Some(end) => i += 4 + end + 3,
                None => break, // Unterminated comment: drop the rest.
            }
            continue;
        }
        // Declaration / processing instruction: drop to the next '>'.
        if input[i..].starts_with("<!") || input[i..].starts_with("<?") {
            flush(&mut buf, &stack, &mut out);
            match input[i..].find('>') {
                Some(end) => i += end + 1,
                None => break,
            }
            continue;
        }
        // Find the end of this tag, honouring quotes.
        let mut j = i + 1;
        let mut quote: Option<u8> = None;
        while j < bytes.len() {
            match (quote, bytes[j]) {
                (None, b'>') => break,
                (None, b'"') | (None, b'\'') => quote = Some(bytes[j]),
                (Some(q), b) if b == q => quote = None,
                _ => {}
            }
            j += 1;
        }
        if j >= bytes.len() {
            // No closing '>': treat the '<' as text.
            buf.push('<');
            i += 1;
            continue;
        }
        let tag_inner = &input[i + 1..j];
        i = j + 1;
        let (closing, name, self_closing) = parse_tag_name(tag_inner);
        let name_lc = name.to_ascii_lowercase();
        if name_lc.is_empty() {
            continue;
        }
        if DROP_CONTENT_TAGS.contains(&name_lc.as_str()) {
            if !closing {
                flush(&mut buf, &stack, &mut out);
                skip_element_content(&input, &mut i, &name_lc);
            }
            continue;
        }
        flush(&mut buf, &stack, &mut out);
        if closing {
            // Pop to the matching open tag (tolerates mis-nesting).
            if let Some(pos) = stack.iter().rposition(|t| t == &name_lc) {
                stack.truncate(pos);
            }
            continue;
        }
        if self_closing || VOID_ELEMENTS.contains(&name_lc.as_str()) {
            continue;
        }
        stack.push(name_lc);
    }
    flush(&mut buf, &stack, &mut out);
    out
}

/// The text of [`extract_text_nodes`], without element paths.
pub fn extract_text_sequence(html: &[u8]) -> Vec<String> {
    extract_text_nodes(html).into_iter().map(|n| n.text).collect()
}

/// All text of the document as one string: every run (whitespace-only
/// runs included) joined in document order, whitespace folded, ends
/// trimmed. This is what the §5.1 item 3 retention check compares.
///
/// Node boundaries are deliberately invisible here. The sanitiser drops
/// tags outside its allowlist but keeps their text, so a run split by
/// `<mark>`, `<sup>`, `<small>`, `<time>`… in the approved page becomes
/// one run in the stored page; comparing node sequences would fail a
/// page that lost nothing. Missing, altered or reordered text still
/// changes this string.
pub fn extract_flat_text(html: &[u8]) -> String {
    let joined: String = extract_runs(html).into_iter().map(|n| n.text).collect();
    fold_whitespace(&joined).trim().to_string()
}

fn flush(buf: &mut String, stack: &[String], out: &mut Vec<TextNode>) {
    if buf.is_empty() {
        return;
    }
    let decoded = decode_entities(buf);
    let normalised = normalize_nfc(&decoded);
    out.push(TextNode {
        path: stack.to_vec(),
        text: fold_whitespace(&normalised),
    });
    buf.clear();
}

/// Split a tag's inner text into (is_closing, name, is_self_closing).
/// Attributes are not needed here.
fn parse_tag_name(inner: &str) -> (bool, String, bool) {
    let inner = inner.trim();
    let (closing, rest) = match inner.strip_prefix('/') {
        Some(r) => (true, r),
        None => (false, inner),
    };
    let mut name = String::new();
    for c in rest.chars() {
        if c.is_ascii_alphanumeric() || c == '-' {
            name.push(c);
        } else {
            break;
        }
    }
    // Self-closing when the trailing '/' follows the tag name, a quote
    // or whitespace — not when it is part of an unquoted attribute
    // value (e.g. `<a href=/>` is an open tag with href="/").
    let trimmed = rest.trim_end();
    let self_closing = !closing
        && trimmed.ends_with('/')
        && (trimmed.len() == name.len() + 1
            || matches!(
                trimmed.as_bytes()[trimmed.len() - 2],
                b'"' | b'\'' | b' ' | b'\t' | b'\n' | b'\r'
            ));
    (closing, name, self_closing)
}

/// Skip element content up to (and including) the matching close tag,
/// counting nesting of the same tag name. Mirrors the sanitiser's
/// helper; kept local so this module never depends on the sanitiser.
fn skip_element_content(input: &str, i: &mut usize, name: &str) {
    let lower = input.to_ascii_lowercase();
    let open = format!("<{name}");
    let close = format!("</{name}");
    let mut depth = 1usize;
    let mut pos = *i;
    while depth > 0 {
        let next_open = lower[pos..].find(&open).map(|p| pos + p);
        let next_close = lower[pos..].find(&close).map(|p| pos + p);
        match (next_open, next_close) {
            (Some(o), Some(c)) if o < c => {
                depth += 1;
                pos = o + open.len();
            }
            (_, Some(c)) => {
                depth -= 1;
                pos = c + close.len();
                if let Some(end) = input[pos..].find('>') {
                    pos += end + 1;
                }
            }
            _ => {
                pos = input.len();
                break;
            }
        }
    }
    *i = pos;
}

/// Fold every run of whitespace to a single space. Leading/trailing
/// single spaces are kept (see [`TextNode::text`]).
fn fold_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for c in s.chars() {
        if c.is_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(c);
            in_ws = false;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Character entities
// ---------------------------------------------------------------------------

/// Common named entities. Unknown entities are left literal (`&foo;`),
/// which is safe for comparisons: both sides go through the same
/// extractor.
const NAMED_ENTITIES: &[(&str, char)] = &[
    ("AElig", '\u{00C6}'),
    ("AMP", '&'),
    ("Aacute", '\u{00C1}'),
    ("Acirc", '\u{00C2}'),
    ("Agrave", '\u{00C0}'),
    ("Alpha", '\u{0391}'),
    ("Aring", '\u{00C5}'),
    ("Atilde", '\u{00C3}'),
    ("Auml", '\u{00C4}'),
    ("Beta", '\u{0392}'),
    ("Ccedil", '\u{00C7}'),
    ("Chi", '\u{03A7}'),
    ("Dagger", '\u{2021}'),
    ("Delta", '\u{0394}'),
    ("Eacute", '\u{00C9}'),
    ("Ecirc", '\u{00CA}'),
    ("Egrave", '\u{00C8}'),
    ("Epsilon", '\u{0395}'),
    ("Eta", '\u{0397}'),
    ("Euml", '\u{00CB}'),
    ("Gamma", '\u{0393}'),
    ("Iacute", '\u{00CD}'),
    ("Icirc", '\u{00CE}'),
    ("Igrave", '\u{00CC}'),
    ("Iota", '\u{0399}'),
    ("Iuml", '\u{00CF}'),
    ("Kappa", '\u{039A}'),
    ("Lambda", '\u{039B}'),
    ("Mu", '\u{039C}'),
    ("Ntilde", '\u{00D1}'),
    ("Nu", '\u{039D}'),
    ("Oacute", '\u{00D3}'),
    ("Ocirc", '\u{00D4}'),
    ("Ograve", '\u{00D2}'),
    ("Omega", '\u{03A9}'),
    ("Omicron", '\u{039F}'),
    ("Oslash", '\u{00D8}'),
    ("Otilde", '\u{00D5}'),
    ("Ouml", '\u{00D6}'),
    ("Phi", '\u{03A6}'),
    ("Pi", '\u{03A0}'),
    ("Prime", '\u{2033}'),
    ("Psi", '\u{03A8}'),
    ("Rho", '\u{03A1}'),
    ("Sigma", '\u{03A3}'),
    ("THORN", '\u{00DE}'),
    ("Tau", '\u{03A4}'),
    ("Theta", '\u{0398}'),
    ("Uacute", '\u{00DA}'),
    ("Ucirc", '\u{00DB}'),
    ("Ugrave", '\u{00D9}'),
    ("Upsilon", '\u{03A5}'),
    ("Uuml", '\u{00DC}'),
    ("Xi", '\u{039E}'),
    ("Yacute", '\u{00DD}'),
    ("Yuml", '\u{0178}'),
    ("Zeta", '\u{0396}'),
    ("aacute", '\u{00E1}'),
    ("acirc", '\u{00E2}'),
    ("acute", '\u{00B4}'),
    ("aelig", '\u{00E6}'),
    ("agrave", '\u{00E0}'),
    ("alpha", '\u{03B1}'),
    ("amp", '&'),
    ("apos", '\''),
    ("aring", '\u{00E5}'),
    ("atilde", '\u{00E3}'),
    ("auml", '\u{00E4}'),
    ("beta", '\u{03B2}'),
    ("brvbar", '\u{00A6}'),
    ("bull", '\u{2022}'),
    ("ccedil", '\u{00E7}'),
    ("cedil", '\u{00B8}'),
    ("cent", '\u{00A2}'),
    ("chi", '\u{03C7}'),
    ("circ", '\u{02C6}'),
    ("copy", '\u{00A9}'),
    ("curren", '\u{00A4}'),
    ("dagger", '\u{2020}'),
    ("deg", '\u{00B0}'),
    ("delta", '\u{03B4}'),
    ("divide", '\u{00F7}'),
    ("eacute", '\u{00E9}'),
    ("ecirc", '\u{00EA}'),
    ("egrave", '\u{00E8}'),
    ("epsilon", '\u{03B5}'),
    ("eta", '\u{03B7}'),
    ("eth", '\u{00F0}'),
    ("euml", '\u{00EB}'),
    ("euro", '\u{20AC}'),
    ("fnof", '\u{0192}'),
    ("frasl", '\u{2044}'),
    ("gamma", '\u{03B3}'),
    ("ge", '\u{2265}'),
    ("gt", '>'),
    ("hellip", '\u{2026}'),
    ("iacute", '\u{00ED}'),
    ("icirc", '\u{00EE}'),
    ("iexcl", '\u{00A1}'),
    ("igrave", '\u{00EC}'),
    ("iota", '\u{03B9}'),
    ("iquest", '\u{00BF}'),
    ("iuml", '\u{00EF}'),
    ("kappa", '\u{03BA}'),
    ("lambda", '\u{03BB}'),
    ("laquo", '\u{00AB}'),
    ("ldquo", '\u{201C}'),
    ("le", '\u{2264}'),
    ("lsquo", '\u{2018}'),
    ("lt", '<'),
    ("macr", '\u{00AF}'),
    ("mdash", '\u{2014}'),
    ("micro", '\u{00B5}'),
    ("middot", '\u{00B7}'),
    ("mu", '\u{03BC}'),
    ("nbsp", '\u{00A0}'),
    ("ndash", '\u{2013}'),
    ("ne", '\u{2260}'),
    ("not", '\u{00AC}'),
    ("ntilde", '\u{00F1}'),
    ("nu", '\u{03BD}'),
    ("oacute", '\u{00F3}'),
    ("ocirc", '\u{00F4}'),
    ("ograve", '\u{00F2}'),
    ("oline", '\u{203E}'),
    ("omega", '\u{03C9}'),
    ("omicron", '\u{03BF}'),
    ("ordf", '\u{00AA}'),
    ("ordm", '\u{00BA}'),
    ("oslash", '\u{00F8}'),
    ("otilde", '\u{00F5}'),
    ("ouml", '\u{00F6}'),
    ("para", '\u{00B6}'),
    ("permil", '\u{2030}'),
    ("phi", '\u{03C6}'),
    ("pi", '\u{03C0}'),
    ("piv", '\u{03D6}'),
    ("plusmn", '\u{00B1}'),
    ("pound", '\u{00A3}'),
    ("prime", '\u{2032}'),
    ("psi", '\u{03C8}'),
    ("quot", '"'),
    ("raquo", '\u{00BB}'),
    ("rdquo", '\u{201D}'),
    ("reg", '\u{00AE}'),
    ("rho", '\u{03C1}'),
    ("rsquo", '\u{2019}'),
    ("sbquo", '\u{201A}'),
    ("sect", '\u{00A7}'),
    ("shy", '\u{00AD}'),
    ("sigma", '\u{03C3}'),
    ("sigmaf", '\u{03C2}'),
    ("sup1", '\u{00B9}'),
    ("sup2", '\u{00B2}'),
    ("sup3", '\u{00B3}'),
    ("szlig", '\u{00DF}'),
    ("tau", '\u{03C4}'),
    ("theta", '\u{03B8}'),
    ("thetasym", '\u{03D1}'),
    ("thorn", '\u{00FE}'),
    ("tilde", '\u{02DC}'),
    ("times", '\u{00D7}'),
    ("trade", '\u{2122}'),
    ("uacute", '\u{00FA}'),
    ("ucirc", '\u{00FB}'),
    ("ugrave", '\u{00F9}'),
    ("uml", '\u{00A8}'),
    ("upsih", '\u{03D2}'),
    ("upsilon", '\u{03C5}'),
    ("uuml", '\u{00FC}'),
    ("xi", '\u{03BE}'),
    ("yacute", '\u{00FD}'),
    ("yen", '\u{00A5}'),
    ("yuml", '\u{00FF}'),
    ("zeta", '\u{03B6}'),
];

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        // An entity reference ends at the first ';' within a short span.
        let semi = after.find(';');
        let decoded = match semi {
            Some(end) if end > 0 && end <= 32 => {
                let name = &after[..end];
                decode_entity_ref(name).map(|c| (c, end))
            }
            _ => None,
        };
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &after[end + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn decode_entity_ref(name: &str) -> Option<char> {
    if let Some(num) = name.strip_prefix('#') {
        let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
            u32::from_str_radix(hex, 16).ok()
        } else {
            num.parse::<u32>().ok()
        }?;
        // 0, surrogates and out-of-range code points become U+FFFD.
        if code == 0 {
            return Some('\u{FFFD}');
        }
        return Some(char::from_u32(code).unwrap_or('\u{FFFD}'));
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    NAMED_ENTITIES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, c)| *c)
}

// ---------------------------------------------------------------------------
// Unicode NFC (bounded implementation — see the module docs)
// ---------------------------------------------------------------------------

/// Canonical decomposition of one precomposed character: (composed,
/// base + combining marks). Single-mark pairs only; the same table
/// drives composition in reverse.
const DECOMPOSITIONS: &[(char, &str)] = &[
    // Latin-1 Supplement.
    ('\u{00C0}', "A\u{0300}"),
    ('\u{00C1}', "A\u{0301}"),
    ('\u{00C2}', "A\u{0302}"),
    ('\u{00C3}', "A\u{0303}"),
    ('\u{00C4}', "A\u{0308}"),
    ('\u{00C5}', "A\u{030A}"),
    ('\u{00C7}', "C\u{0327}"),
    ('\u{00C8}', "E\u{0300}"),
    ('\u{00C9}', "E\u{0301}"),
    ('\u{00CA}', "E\u{0302}"),
    ('\u{00CB}', "E\u{0308}"),
    ('\u{00CC}', "I\u{0300}"),
    ('\u{00CD}', "I\u{0301}"),
    ('\u{00CE}', "I\u{0302}"),
    ('\u{00CF}', "I\u{0308}"),
    ('\u{00D1}', "N\u{0303}"),
    ('\u{00D2}', "O\u{0300}"),
    ('\u{00D3}', "O\u{0301}"),
    ('\u{00D4}', "O\u{0302}"),
    ('\u{00D5}', "O\u{0303}"),
    ('\u{00D6}', "O\u{0308}"),
    ('\u{00D9}', "U\u{0300}"),
    ('\u{00DA}', "U\u{0301}"),
    ('\u{00DB}', "U\u{0302}"),
    ('\u{00DC}', "U\u{0308}"),
    ('\u{00DD}', "Y\u{0301}"),
    ('\u{00E0}', "a\u{0300}"),
    ('\u{00E1}', "a\u{0301}"),
    ('\u{00E2}', "a\u{0302}"),
    ('\u{00E3}', "a\u{0303}"),
    ('\u{00E4}', "a\u{0308}"),
    ('\u{00E5}', "a\u{030A}"),
    ('\u{00E7}', "c\u{0327}"),
    ('\u{00E8}', "e\u{0300}"),
    ('\u{00E9}', "e\u{0301}"),
    ('\u{00EA}', "e\u{0302}"),
    ('\u{00EB}', "e\u{0308}"),
    ('\u{00EC}', "i\u{0300}"),
    ('\u{00ED}', "i\u{0301}"),
    ('\u{00EE}', "i\u{0302}"),
    ('\u{00EF}', "i\u{0308}"),
    ('\u{00F1}', "n\u{0303}"),
    ('\u{00F2}', "o\u{0300}"),
    ('\u{00F3}', "o\u{0301}"),
    ('\u{00F4}', "o\u{0302}"),
    ('\u{00F5}', "o\u{0303}"),
    ('\u{00F6}', "o\u{0308}"),
    ('\u{00F9}', "u\u{0300}"),
    ('\u{00FA}', "u\u{0301}"),
    ('\u{00FB}', "u\u{0302}"),
    ('\u{00FC}', "u\u{0308}"),
    ('\u{00FD}', "y\u{0301}"),
    ('\u{00FF}', "y\u{0308}"),
    // Latin Extended-A.
    ('\u{0100}', "A\u{0304}"),
    ('\u{0101}', "a\u{0304}"),
    ('\u{0102}', "A\u{0306}"),
    ('\u{0103}', "a\u{0306}"),
    ('\u{0104}', "A\u{0328}"),
    ('\u{0105}', "a\u{0328}"),
    ('\u{0106}', "C\u{0301}"),
    ('\u{0107}', "c\u{0301}"),
    ('\u{0108}', "C\u{0302}"),
    ('\u{0109}', "c\u{0302}"),
    ('\u{010A}', "C\u{0307}"),
    ('\u{010B}', "c\u{0307}"),
    ('\u{010C}', "C\u{030C}"),
    ('\u{010D}', "c\u{030C}"),
    ('\u{010E}', "D\u{030C}"),
    ('\u{010F}', "d\u{030C}"),
    ('\u{0112}', "E\u{0304}"),
    ('\u{0113}', "e\u{0304}"),
    ('\u{0114}', "E\u{0306}"),
    ('\u{0115}', "e\u{0306}"),
    ('\u{0116}', "E\u{0307}"),
    ('\u{0117}', "e\u{0307}"),
    ('\u{0118}', "E\u{0328}"),
    ('\u{0119}', "e\u{0328}"),
    ('\u{011A}', "E\u{030C}"),
    ('\u{011B}', "e\u{030C}"),
    ('\u{011C}', "G\u{0302}"),
    ('\u{011D}', "g\u{0302}"),
    ('\u{011E}', "G\u{0306}"),
    ('\u{011F}', "g\u{0306}"),
    ('\u{0120}', "G\u{0307}"),
    ('\u{0121}', "g\u{0307}"),
    ('\u{0122}', "G\u{0327}"),
    ('\u{0123}', "g\u{0327}"),
    ('\u{0124}', "H\u{0302}"),
    ('\u{0125}', "h\u{0302}"),
    ('\u{0128}', "I\u{0303}"),
    ('\u{0129}', "i\u{0303}"),
    ('\u{012A}', "I\u{0304}"),
    ('\u{012B}', "i\u{0304}"),
    ('\u{012C}', "I\u{0306}"),
    ('\u{012D}', "i\u{0306}"),
    ('\u{012E}', "I\u{0328}"),
    ('\u{012F}', "i\u{0328}"),
    ('\u{0130}', "I\u{0307}"),
    ('\u{0134}', "J\u{0302}"),
    ('\u{0135}', "j\u{0302}"),
    ('\u{0136}', "K\u{0327}"),
    ('\u{0137}', "k\u{0327}"),
    ('\u{0139}', "L\u{0301}"),
    ('\u{013A}', "l\u{0301}"),
    ('\u{013B}', "L\u{0327}"),
    ('\u{013C}', "l\u{0327}"),
    ('\u{013D}', "L\u{030C}"),
    ('\u{013E}', "l\u{030C}"),
    ('\u{0143}', "N\u{0301}"),
    ('\u{0144}', "n\u{0301}"),
    ('\u{0145}', "N\u{0327}"),
    ('\u{0146}', "n\u{0327}"),
    ('\u{0147}', "N\u{030C}"),
    ('\u{0148}', "n\u{030C}"),
    ('\u{014C}', "O\u{0304}"),
    ('\u{014D}', "o\u{0304}"),
    ('\u{014E}', "O\u{0306}"),
    ('\u{014F}', "o\u{0306}"),
    ('\u{0150}', "O\u{030B}"),
    ('\u{0151}', "o\u{030B}"),
    ('\u{0154}', "R\u{0301}"),
    ('\u{0155}', "r\u{0301}"),
    ('\u{0156}', "R\u{0327}"),
    ('\u{0157}', "r\u{0327}"),
    ('\u{0158}', "R\u{030C}"),
    ('\u{0159}', "r\u{030C}"),
    ('\u{015A}', "S\u{0301}"),
    ('\u{015B}', "s\u{0301}"),
    ('\u{015C}', "S\u{0302}"),
    ('\u{015D}', "s\u{0302}"),
    ('\u{015E}', "S\u{0327}"),
    ('\u{015F}', "s\u{0327}"),
    ('\u{0160}', "S\u{030C}"),
    ('\u{0161}', "s\u{030C}"),
    ('\u{0162}', "T\u{0327}"),
    ('\u{0163}', "t\u{0327}"),
    ('\u{0164}', "T\u{030C}"),
    ('\u{0165}', "t\u{030C}"),
    ('\u{0168}', "U\u{0303}"),
    ('\u{0169}', "u\u{0303}"),
    ('\u{016A}', "U\u{0304}"),
    ('\u{016B}', "u\u{0304}"),
    ('\u{016C}', "U\u{0306}"),
    ('\u{016D}', "u\u{0306}"),
    ('\u{016E}', "U\u{030A}"),
    ('\u{016F}', "u\u{030A}"),
    ('\u{0170}', "U\u{030B}"),
    ('\u{0171}', "u\u{030B}"),
    ('\u{0172}', "U\u{0328}"),
    ('\u{0173}', "u\u{0328}"),
    ('\u{0174}', "W\u{0302}"),
    ('\u{0175}', "w\u{0302}"),
    ('\u{0176}', "Y\u{0302}"),
    ('\u{0177}', "y\u{0302}"),
    ('\u{0178}', "Y\u{0308}"),
    ('\u{0179}', "Z\u{0301}"),
    ('\u{017A}', "z\u{0301}"),
    ('\u{017B}', "Z\u{0307}"),
    ('\u{017C}', "z\u{0307}"),
    ('\u{017D}', "Z\u{030C}"),
    ('\u{017E}', "z\u{030C}"),
    ('\u{01CD}', "A\u{030C}"),
    ('\u{01CE}', "a\u{030C}"),
    ('\u{01CF}', "I\u{030C}"),
    ('\u{01D0}', "i\u{030C}"),
    ('\u{01D1}', "O\u{030C}"),
    ('\u{01D2}', "o\u{030C}"),
    ('\u{01D3}', "U\u{030C}"),
    ('\u{01D4}', "u\u{030C}"),
    ('\u{01E6}', "G\u{030C}"),
    ('\u{01E7}', "g\u{030C}"),
    ('\u{01E8}', "K\u{030C}"),
    ('\u{01E9}', "k\u{030C}"),
    ('\u{01EA}', "O\u{0328}"),
    ('\u{01EB}', "o\u{0328}"),
    ('\u{01F0}', "J\u{030C}"),
    ('\u{01F4}', "G\u{0301}"),
    ('\u{01F5}', "g\u{0301}"),
    ('\u{01F8}', "N\u{0300}"),
    ('\u{01F9}', "n\u{0300}"),
    // Greek.
    ('\u{0386}', "\u{0391}\u{0301}"),
    ('\u{0388}', "\u{0395}\u{0301}"),
    ('\u{0389}', "\u{0397}\u{0301}"),
    ('\u{038A}', "\u{0399}\u{0301}"),
    ('\u{038C}', "\u{039F}\u{0301}"),
    ('\u{038E}', "\u{03A5}\u{0301}"),
    ('\u{038F}', "\u{03A9}\u{0301}"),
    ('\u{03AC}', "\u{03B1}\u{0301}"),
    ('\u{03AD}', "\u{03B5}\u{0301}"),
    ('\u{03AE}', "\u{03B7}\u{0301}"),
    ('\u{03AF}', "\u{03B9}\u{0301}"),
    ('\u{03CC}', "\u{03BF}\u{0301}"),
    ('\u{03CD}', "\u{03C5}\u{0301}"),
    ('\u{03CE}', "\u{03C9}\u{0301}"),
    ('\u{03CA}', "\u{03B9}\u{0308}"),
    ('\u{03CB}', "\u{03C5}\u{0308}"),
    // Cyrillic.
    ('\u{0401}', "\u{0415}\u{0308}"),
    ('\u{0419}', "\u{0418}\u{0306}"),
    ('\u{0439}', "\u{0438}\u{0306}"),
    ('\u{0451}', "\u{0435}\u{0308}"),
];

/// Canonical combining class for the combining-mark blocks this
/// implementation covers. Anything else reports 0 (a starter): it is
/// preserved in order but never reordered or composed.
fn ccc(c: char) -> u16 {
    let cp = c as u32;
    match cp {
        0x0345 => 240,
        0x0300..=0x036F => 230,
        0x0483..=0x0489 => 230,
        0x0591..=0x05BD => 220,
        0x05BF | 0x05C1..=0x05C2 | 0x05C4..=0x05C5 | 0x05C7 => 230,
        0x0610..=0x061A => 230,
        0x064B..=0x065F => 230,
        0x0670 => 230,
        0x06D6..=0x06DC => 230,
        0x06DF..=0x06E4 => 230,
        0x06E7..=0x06E8 => 230,
        0x06EA..=0x06ED => 230,
        0x0711 => 230,
        0x0730..=0x074A => 230,
        0x07A6..=0x07B0 => 230,
        0x07EB..=0x07F3 => 230,
        0x0816..=0x0819 => 230,
        0x081B..=0x0823 => 230,
        0x0825..=0x0827 => 230,
        0x0829..=0x082D => 230,
        0x0859..=0x085B => 230,
        0x1AB0..=0x1AFF => 230,
        0x1DC0..=0x1DFF => 230,
        0x20D0..=0x20F0 => 230,
        0xFE20..=0xFE2F => 230,
        _ => 0,
    }
}

/// Normalise to NFC (bounded implementation — see the module docs).
pub fn normalize_nfc(s: &str) -> String {
    // 1. Canonical decomposition.
    let mut chars: Vec<char> = Vec::with_capacity(s.len());
    for c in s.chars() {
        decompose_char(c, &mut chars);
    }
    // 2. Canonical reordering of combining marks.
    canonical_order(&mut chars);
    // 3. Canonical composition.
    recompose(&chars)
}

fn decompose_char(c: char, out: &mut Vec<char>) {
    let cp = c as u32;
    // Hangul syllable: algorithmic decomposition into L, V, (T).
    if (0xAC00..=0xD7A3).contains(&cp) {
        let s_index = cp - 0xAC00;
        let l = 0x1100 + s_index / 588;
        let v = 0x1161 + (s_index % 588) / 28;
        let t = s_index % 28;
        out.push(char::from_u32(l).unwrap());
        out.push(char::from_u32(v).unwrap());
        if t > 0 {
            out.push(char::from_u32(0x11A7 + t).unwrap());
        }
        return;
    }
    if let Some((_, decomp)) = DECOMPOSITIONS.iter().find(|(k, _)| *k == c) {
        out.extend(decomp.chars());
        return;
    }
    out.push(c);
}

fn canonical_order(chars: &mut [char]) {
    let mut i = 1;
    while i < chars.len() {
        let c = ccc(chars[i]);
        if c != 0 {
            let mut j = i;
            while j > 0 && ccc(chars[j - 1]) > c {
                chars.swap(j - 1, j);
                j -= 1;
            }
        }
        i += 1;
    }
}

/// Compose a starter with one combining mark, via the decomposition
/// table in reverse (single-mark pairs only).
fn compose_pair(starter: char, mark: char) -> Option<char> {
    DECOMPOSITIONS.iter().find_map(|(composed, decomp)| {
        let mut it = decomp.chars();
        match (it.next(), it.next(), it.next()) {
            (Some(base), Some(m), None) if base == starter && m == mark => Some(*composed),
            _ => None,
        }
    })
}

fn recompose(chars: &[char]) -> String {
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    // Index of the last starter in `out`, if any.
    let mut starter_idx: Option<usize> = None;
    // ccc of the last appended combining mark; 0 means "not blocked".
    let mut last_ccc: u16 = 0;
    for &c in chars {
        // Hangul: L + V -> LV, LV + T -> LVT.
        if let Some(&last) = out.last() {
            let last_cp = last as u32;
            let c_cp = c as u32;
            if (0x1100..=0x1112).contains(&last_cp) && (0x1161..=0x1175).contains(&c_cp) {
                let lv = 0xAC00 + (last_cp - 0x1100) * 588 + (c_cp - 0x1161) * 28;
                let last_pos = out.len() - 1;
                out[last_pos] = char::from_u32(lv).unwrap();
                starter_idx = Some(last_pos);
                last_ccc = 0;
                continue;
            }
            if (0xAC00..=0xD7A3).contains(&last_cp)
                && (last_cp - 0xAC00) % 28 == 0
                && (0x11A8..=0x11C2).contains(&c_cp)
            {
                let lvt = last_cp + (c_cp - 0x11A7);
                let last_pos = out.len() - 1;
                out[last_pos] = char::from_u32(lvt).unwrap();
                starter_idx = Some(last_pos);
                last_ccc = 0;
                continue;
            }
        }
        let c_ccc = ccc(c);
        if c_ccc == 0 {
            starter_idx = Some(out.len());
            last_ccc = 0;
            out.push(c);
            continue;
        }
        // Combining mark: try to compose with the starter unless blocked
        // by an intervening mark of equal or greater ccc.
        let mut composed = false;
        if let Some(si) = starter_idx {
            if last_ccc < c_ccc {
                if let Some(m) = compose_pair(out[si], c) {
                    out[si] = m;
                    composed = true;
                }
            }
        }
        if !composed {
            out.push(c);
            last_ccc = c_ccc;
        }
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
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
        assert_eq!(texts("<p>&nosuchentity; &amp</p>"), vec!["&nosuchentity; &amp"]);
        assert_eq!(texts("<p>&#0;&#xD800;</p>"), vec!["\u{FFFD}\u{FFFD}"]);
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
    fn flat_text_ignores_node_boundaries_but_not_content() {
        let flat = |h: &str| extract_flat_text(h.as_bytes());
        // A run split by an inline tag reads the same as the merged run
        // the sanitiser leaves behind once it drops that tag.
        assert_eq!(flat("<p>价格 <mark>4600</mark> 元</p>"), "价格 4600 元");
        assert_eq!(flat("<p>价格 4600 元</p>"), "价格 4600 元");
        assert_eq!(flat("<p>见文献<sup>[3]</sup>。</p>"), flat("<p>见文献[3]。</p>"));
        // Whitespace-only runs between dropped tags still count.
        assert_eq!(flat("<dt>甲</dt> <dd>乙</dd>"), flat("甲 乙"));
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
}
