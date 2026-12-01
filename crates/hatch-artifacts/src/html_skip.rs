//! Find the end of dropped elements without copying the remaining document.

/// In an HTML document with scripting enabled, these elements need a
/// matching end tag even if their text looks like nested markup.
pub(crate) const RAW_TEXT_TAGS: &[&str] =
    &["iframe", "noscript", "script", "style", "textarea", "title"];

/// Return how many bytes the dropped element occupies, starting at its
/// opening '<'. The caller has already found the end of the opening tag.
pub(crate) fn dropped_element_len(input: &str, opening_len: usize, name: &str) -> usize {
    let foreign = matches!(name, "svg" | "math");
    if foreign
        && tag_name(&input[1..])
            .and_then(|(_, _, attrs)| after_tag(attrs))
            .is_some_and(|(_, self_closing)| self_closing)
    {
        return opening_len;
    }

    let mut rest = &input[opening_len..];
    if RAW_TEXT_TAGS.contains(&name) {
        return input.len() - after_raw_text(rest, name).len();
    }

    let mut depth = 1;
    while let Some(open) = rest.find('<') {
        rest = &rest[open + 1..];
        if let Some(comment) = rest.strip_prefix("!--") {
            rest = after_delimiter(comment, "-->");
            continue;
        }
        if foreign {
            if let Some(cdata) = rest.strip_prefix("![CDATA[") {
                rest = after_delimiter(cdata, "]]>");
                continue;
            }
        }
        if rest.starts_with(['!', '?']) {
            rest = after_delimiter(rest, ">");
            continue;
        }
        let Some((closing, candidate, attrs)) = tag_name(rest) else {
            continue;
        };
        let Some((tail, self_closing)) = after_tag(attrs) else {
            break;
        };
        rest = tail;
        if foreign && self_closing && !closing {
            continue;
        }
        if candidate.eq_ignore_ascii_case(name) {
            if closing {
                depth -= 1;
                if depth == 0 {
                    return input.len() - rest.len();
                }
            } else {
                depth += 1;
            }
        } else if !closing
            && RAW_TEXT_TAGS
                .iter()
                .any(|tag| candidate.eq_ignore_ascii_case(tag))
        {
            rest = after_raw_text(rest, candidate);
        }
    }
    input.len()
}

fn after_raw_text<'a>(input: &'a str, name: &str) -> &'a str {
    for (index, _) in input.match_indices("</") {
        if let Some((_, candidate, attrs)) = tag_name(&input[index + 1..]) {
            if candidate.eq_ignore_ascii_case(name) {
                return after_tag(attrs).map_or("", |(tail, _)| tail);
            }
        }
    }
    ""
}

fn after_delimiter<'a>(input: &'a str, delimiter: &str) -> &'a str {
    input.split_once(delimiter).map_or("", |(_, tail)| tail)
}

/// Parse the exact tag name after '<', leaving the attributes and '>'.
fn tag_name(input: &str) -> Option<(bool, &str, &str)> {
    let (closing, rest) = input
        .strip_prefix('/')
        .map_or((false, input), |tail| (true, tail));
    if !rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    let end = tag_name_end(rest);
    Some((closing, &rest[..end], &rest[end..]))
}

pub(crate) fn tag_name_end(input: &str) -> usize {
    input
        .find(|c| html_space(c) || matches!(c, '/' | '>'))
        .unwrap_or(input.len())
}

/// Find '>' outside quoted attributes. In an unquoted attribute value,
/// '/' belongs to the value and does not make the element self-closing.
fn after_tag(mut attrs: &str) -> Option<(&str, bool)> {
    loop {
        attrs = attrs.trim_start_matches(html_space);
        if let Some(tail) = attrs.strip_prefix('>') {
            return Some((tail, false));
        }
        if let Some(tail) = attrs.strip_prefix("/>") {
            return Some((tail, true));
        }
        if let Some(tail) = attrs.strip_prefix('/') {
            attrs = tail;
            continue;
        }
        if attrs.is_empty() {
            return None;
        }
        let end = attrs
            .find(|c| html_space(c) || matches!(c, '=' | '/' | '>'))
            .unwrap_or(attrs.len());
        attrs = attrs[end.max(1)..].trim_start_matches(html_space);
        if let Some(value) = attrs.strip_prefix('=') {
            let value = value.trim_start_matches(html_space);
            if let Some(quote @ ('\'' | '"')) = value.chars().next() {
                attrs = value[1..].split_once(quote)?.1;
            } else {
                let end = value
                    .find(|c| html_space(c) || c == '>')
                    .unwrap_or(value.len());
                attrs = &value[end..];
            }
        }
    }
}

fn html_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c')
}
