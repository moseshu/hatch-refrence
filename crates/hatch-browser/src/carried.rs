//! Whether a request a page sent carries what was filled in on it. Of the
//! requests after a click, that tells the submission from one that checks
//! something first, or counts clicks.

use serde_json::Value;

/// Reads `application/x-www-form-urlencoded` text.
pub(crate) fn decode_form(body: &str) -> String {
    let bytes = body.replace('+', " ").into_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&String::from_utf8_lossy(&bytes[i + 1..i + 3]), 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Without what a page may well change on the way: case, spaces, punctuation.
fn plain(value: &str) -> String {
    value.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

fn values_of_pairs(text: &str, out: &mut Vec<String>) {
    out.extend(text.split('&').map(|pair| decode_form(pair.split_once('=').map_or(pair, |(_, value)| value))));
}

fn values_of_json(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Array(items) => items.iter().for_each(|v| values_of_json(v, out)),
        Value::Object(map) => map.values().for_each(|v| values_of_json(v, out)),
        Value::String(text) => {
            // JSON within JSON, as some interfaces take it.
            if let Ok(inner @ (Value::Array(_) | Value::Object(_))) = serde_json::from_str(text) {
                values_of_json(&inner, out);
            }
            out.push(text.clone());
        }
        Value::Number(n) => out.push(n.to_string()),
        Value::Bool(_) | Value::Null => {}
    }
}

/// The values in `request`, as DevTools describes it: in its address and in
/// its body, be that a form, a multipart form or JSON.
fn values(request: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let text = |key: &str| request.get(key).and_then(Value::as_str).unwrap_or("");
    if let Some((_, query)) = text("url").split_once('?') {
        values_of_pairs(query, &mut out);
    }
    let body = text("postData");
    if let Ok(json) = serde_json::from_str::<Value>(body) {
        values_of_json(&json, &mut out);
    } else if body.contains("form-data;") {
        out.extend(body.split("\r\n--").filter_map(|part| part.split_once("\r\n\r\n")).map(|(_, v)| v.to_string()));
    } else {
        values_of_pairs(body, &mut out);
    }
    out
}

/// Whether `request` carries every one of `filled`. True when nothing was.
pub(crate) fn carries(request: &Value, filled: &[String]) -> bool {
    let values: Vec<String> = values(request).iter().map(|v| plain(v)).collect();
    filled.iter().map(|v| plain(v)).filter(|v| !v.is_empty()).all(|wanted| {
        // A short one is found in anything.
        let within = wanted.chars().count() >= 4;
        values.iter().any(|v| *v == wanted || (within && v.contains(&wanted)))
    })
}

#[cfg(test)]
#[path = "../tests/unit/carried.rs"]
mod tests;
