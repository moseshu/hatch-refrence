//! A conservative check of tool arguments against the tool's own input
//! schema, for paths that must not act on arguments the tool never
//! promised to accept (a revision replaces a valid pending proposal, so a
//! malformed one must never take its place).
//!
//! It reads the JSON Schema assertions tool schemas here use: `type`,
//! `enum`, `const`, the object keywords (`properties`, `required`,
//! `additionalProperties`, `minProperties`, `maxProperties`), the array
//! keywords (`items` as one schema, `minItems`, `maxItems`,
//! `uniqueItems`), the string keywords (`minLength`, `maxLength`,
//! `pattern`) and the number keywords (`minimum`, `maximum`,
//! `exclusiveMinimum`, `exclusiveMaximum` in either draft's form,
//! `multipleOf`), the number keywords compared in exact decimal, never
//! as floats. Pure annotations (`description`, `title`, `default`, …)
//! are skipped. Any other keyword on a schema the value is checked
//! against, such as `oneOf`, `$ref` or `format`, makes the check
//! [`SchemaError::Unreadable`]: what it cannot read it never vouches for.

use serde_json::Value;

/// Why arguments were not accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemaError {
    /// The arguments break the schema: the first violation, by path
    /// (`$.qty`).
    Invalid(String),
    /// The schema says something this check cannot judge, so it cannot
    /// tell whether the arguments fit.
    Unreadable(String),
}

/// Keywords that never constrain a value.
const ANNOTATIONS: &[&str] = &[
    "description",
    "title",
    "default",
    "examples",
    "example",
    "$schema",
    "$id",
    "$comment",
    "deprecated",
    "readOnly",
    "writeOnly",
];

/// Keywords this check reads.
const ASSERTIONS: &[&str] = &[
    "type",
    "enum",
    "const",
    "properties",
    "required",
    "additionalProperties",
    "minProperties",
    "maxProperties",
    "items",
    "minItems",
    "maxItems",
    "uniqueItems",
    "minLength",
    "maxLength",
    "pattern",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
];

/// `Ok` when `value` fits `schema` as far as this check reads it.
pub fn check(schema: &Value, value: &Value) -> Result<(), SchemaError> {
    check_at(schema, value, "$")
}

fn invalid(m: String) -> Result<(), SchemaError> {
    Err(SchemaError::Invalid(m))
}

fn unreadable(m: String) -> Result<(), SchemaError> {
    Err(SchemaError::Unreadable(m))
}

fn type_matches(name: &str, value: &Value) -> Option<bool> {
    Some(match name {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "number" => value.is_number(),
        "integer" => {
            value.is_i64()
                || value.is_u64()
                || value.as_f64().is_some_and(|f| f.is_finite() && f.fract() == 0.0)
        }
        _ => return None,
    })
}

/// A non-negative integer keyword (`minLength`, `maxItems`, …).
fn count(schema: &serde_json::Map<String, Value>, key: &str, path: &str) -> Result<Option<u64>, SchemaError> {
    match schema.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .or_else(|| v.as_f64().filter(|f| *f >= 0.0 && f.fract() == 0.0).map(|f| f as u64))
            .map(Some)
            .ok_or_else(|| SchemaError::Unreadable(format!("{path}: `{key}` is not a count"))),
    }
}

/// An exact decimal: `m / 10^scale`. Numbers are compared in this form,
/// never as `f64`, so neither a large integer nor a fraction is rounded
/// into a bound it breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dec {
    m: i128,
    scale: u32,
}

/// Floats at or beyond 2^53 may already be a rounded neighbour of what
/// was written; they are never read as exact.
const EXACT_FLOAT_LIMIT: f64 = 9_007_199_254_740_992.0;

impl Dec {
    /// The exact value of a JSON number, or `None` when it cannot be
    /// known exactly (a float that is not finite, or so large its
    /// integer part may have been rounded on parsing).
    fn of(n: &serde_json::Number) -> Option<Dec> {
        if let Some(i) = n.as_i64() {
            return Some(Dec { m: i128::from(i), scale: 0 });
        }
        if let Some(u) = n.as_u64() {
            return Some(Dec { m: i128::from(u), scale: 0 });
        }
        let f = n.as_f64()?;
        if !f.is_finite() || f.abs() >= EXACT_FLOAT_LIMIT {
            return None;
        }
        // `Display` of an `f64` is its shortest round-trip decimal, without
        // an exponent: the number as written, for every float JSON gives.
        Dec::parse(&format!("{f}"))
    }

    fn parse(text: &str) -> Option<Dec> {
        let (negative, digits) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (int, frac) = digits.split_once('.').unwrap_or((digits, ""));
        if int.is_empty() || !int.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let frac = frac.trim_end_matches('0');
        let mut m: i128 = 0;
        for b in int.bytes().chain(frac.bytes()) {
            m = m.checked_mul(10)?.checked_add(i128::from(b - b'0'))?;
        }
        Some(Dec { m: if negative { -m } else { m }, scale: u32::try_from(frac.len()).ok()? })
    }

    /// Both mantissas at one scale, or `None` on overflow.
    fn aligned(self, other: Dec) -> Option<(i128, i128)> {
        let scale = self.scale.max(other.scale);
        let lift = |d: Dec| d.m.checked_mul(10_i128.checked_pow(scale - d.scale)?);
        Some((lift(self)?, lift(other)?))
    }

    fn compare(self, other: Dec) -> Option<std::cmp::Ordering> {
        let (a, b) = self.aligned(other)?;
        Some(a.cmp(&b))
    }

    /// Whether `self` is a whole multiple of `step` (`step` positive).
    fn multiple_of(self, step: Dec) -> Option<bool> {
        let (a, b) = self.aligned(step)?;
        Some(b != 0 && a % b == 0)
    }
}

/// A number keyword (`minimum`, `multipleOf`, …), exactly.
fn bound(schema: &serde_json::Map<String, Value>, key: &str, path: &str) -> Result<Option<Dec>, SchemaError> {
    match schema.get(key) {
        None => Ok(None),
        Some(Value::Number(n)) => Dec::of(n)
            .map(Some)
            .ok_or_else(|| SchemaError::Unreadable(format!("{path}: `{key}` cannot be read exactly"))),
        Some(_) => Err(SchemaError::Unreadable(format!("{path}: `{key}` is not a number"))),
    }
}

fn check_number(
    schema: &serde_json::Map<String, Value>,
    n: &serde_json::Number,
    path: &str,
) -> Result<(), SchemaError> {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let needs_number = ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum", "multipleOf"]
        .iter()
        .any(|k| schema.contains_key(*k));
    if !needs_number {
        return Ok(());
    }
    let Some(value) = Dec::of(n) else {
        return unreadable(format!("{path}: {n} cannot be compared exactly"));
    };
    let order_of = |bound: Dec| {
        value
            .compare(bound)
            .ok_or_else(|| SchemaError::Unreadable(format!("{path}: {n} cannot be compared exactly")))
    };
    // Draft 4 writes an exclusive bound as `exclusiveMinimum: true` beside
    // `minimum`; later drafts write the bound itself.
    let flag = |key: &str| matches!(schema.get(key), Some(Value::Bool(true)));
    let exclusive = |key: &str| -> Result<Option<Dec>, SchemaError> {
        match schema.get(key) {
            Some(Value::Bool(_)) => Ok(None),
            _ => bound(schema, key, path),
        }
    };
    let shown = |key: &str| schema.get(key).map(Value::to_string).unwrap_or_default();
    if let Some(min) = bound(schema, "minimum", path)? {
        let order = order_of(min)?;
        if order == Less || (flag("exclusiveMinimum") && order == Equal) {
            let note = if flag("exclusiveMinimum") { " (exclusive)" } else { "" };
            return invalid(format!("{path} must be at least {}{note}", shown("minimum")));
        }
    }
    if let Some(max) = bound(schema, "maximum", path)? {
        let order = order_of(max)?;
        if order == Greater || (flag("exclusiveMaximum") && order == Equal) {
            let note = if flag("exclusiveMaximum") { " (exclusive)" } else { "" };
            return invalid(format!("{path} must be at most {}{note}", shown("maximum")));
        }
    }
    if let Some(min) = exclusive("exclusiveMinimum")? {
        if order_of(min)? != Greater {
            return invalid(format!("{path} must be greater than {}", shown("exclusiveMinimum")));
        }
    }
    if let Some(max) = exclusive("exclusiveMaximum")? {
        if order_of(max)? != Less {
            return invalid(format!("{path} must be less than {}", shown("exclusiveMaximum")));
        }
    }
    if let Some(step) = bound(schema, "multipleOf", path)? {
        if step.m <= 0 {
            return unreadable(format!("{path}: `multipleOf` is not positive"));
        }
        match value.multiple_of(step) {
            Some(true) => {}
            Some(false) => return invalid(format!("{path} must be a multiple of {}", shown("multipleOf"))),
            None => return unreadable(format!("{path}: {n} cannot be compared exactly")),
        }
    }
    Ok(())
}

fn check_at(schema: &Value, value: &Value, path: &str) -> Result<(), SchemaError> {
    let schema = match schema {
        Value::Bool(true) => return Ok(()),
        Value::Bool(false) => return invalid(format!("{path} is not accepted")),
        Value::Object(schema) => schema,
        _ => return unreadable(format!("{path}: the schema is not an object")),
    };
    if let Some(key) = schema
        .keys()
        .find(|k| !ANNOTATIONS.contains(&k.as_str()) && !ASSERTIONS.contains(&k.as_str()))
    {
        return unreadable(format!("{path}: cannot check `{key}`"));
    }

    if let Some(t) = schema.get("type") {
        let names: Vec<&str> = match t {
            Value::String(name) => vec![name.as_str()],
            Value::Array(names) if names.iter().all(Value::is_string) => {
                names.iter().filter_map(Value::as_str).collect()
            }
            _ => return unreadable(format!("{path}: `type` is not a name or a list of names")),
        };
        let mut fits = false;
        for name in &names {
            match type_matches(name, value) {
                Some(true) => fits = true,
                Some(false) => {}
                None => return unreadable(format!("{path}: unknown type `{name}`")),
            }
        }
        if !fits {
            return invalid(format!("{path} must be {}", names.join(" or ")));
        }
    }
    if let Some(allowed) = schema.get("enum") {
        let Some(allowed) = allowed.as_array() else {
            return unreadable(format!("{path}: `enum` is not a list"));
        };
        if !allowed.contains(value) {
            return invalid(format!("{path} must be one of {}", Value::Array(allowed.clone())));
        }
    }
    if let Some(want) = schema.get("const") {
        if want != value {
            return invalid(format!("{path} must be {want}"));
        }
    }

    match value {
        Value::Object(object) => {
            let properties = match schema.get("properties") {
                None => None,
                Some(Value::Object(p)) => Some(p),
                Some(_) => return unreadable(format!("{path}: `properties` is not an object")),
            };
            if let Some(required) = schema.get("required") {
                let Some(required) = required.as_array().filter(|r| r.iter().all(Value::is_string)) else {
                    return unreadable(format!("{path}: `required` is not a list of names"));
                };
                for name in required.iter().filter_map(Value::as_str) {
                    if !object.contains_key(name) {
                        return invalid(format!("{path}.{name} is required"));
                    }
                }
            }
            if let Some(min) = count(schema, "minProperties", path)? {
                if (object.len() as u64) < min {
                    return invalid(format!("{path} needs at least {min} arguments"));
                }
            }
            if let Some(max) = count(schema, "maxProperties", path)? {
                if object.len() as u64 > max {
                    return invalid(format!("{path} takes at most {max} arguments"));
                }
            }
            for (name, item) in object {
                let sub = format!("{path}.{name}");
                match properties.and_then(|p| p.get(name)) {
                    Some(s) => check_at(s, item, &sub)?,
                    None => match schema.get("additionalProperties") {
                        None => {}
                        Some(Value::Bool(false)) => {
                            return invalid(format!("{sub} is not an accepted argument"))
                        }
                        Some(extra) => check_at(extra, item, &sub)?,
                    },
                }
            }
        }
        Value::Array(array) => {
            match schema.get("items") {
                None => {}
                Some(items @ (Value::Object(_) | Value::Bool(_))) => {
                    for (i, item) in array.iter().enumerate() {
                        check_at(items, item, &format!("{path}[{i}]"))?;
                    }
                }
                Some(_) => return unreadable(format!("{path}: `items` is not one schema")),
            }
            if let Some(min) = count(schema, "minItems", path)? {
                if (array.len() as u64) < min {
                    return invalid(format!("{path} needs at least {min} items"));
                }
            }
            if let Some(max) = count(schema, "maxItems", path)? {
                if array.len() as u64 > max {
                    return invalid(format!("{path} takes at most {max} items"));
                }
            }
            match schema.get("uniqueItems") {
                None | Some(Value::Bool(false)) => {}
                Some(Value::Bool(true)) => {
                    for (i, item) in array.iter().enumerate() {
                        if array[..i].contains(item) {
                            return invalid(format!("{path}[{i}] repeats an earlier item"));
                        }
                    }
                }
                Some(_) => return unreadable(format!("{path}: `uniqueItems` is not true or false")),
            }
        }
        Value::String(text) => {
            let chars = text.chars().count() as u64;
            if let Some(min) = count(schema, "minLength", path)? {
                if chars < min {
                    return invalid(format!("{path} needs at least {min} characters"));
                }
            }
            if let Some(max) = count(schema, "maxLength", path)? {
                if chars > max {
                    return invalid(format!("{path} takes at most {max} characters"));
                }
            }
            if let Some(pattern) = schema.get("pattern") {
                let re = pattern
                    .as_str()
                    .and_then(|p| regex::Regex::new(p).ok())
                    .ok_or_else(|| SchemaError::Unreadable(format!("{path}: cannot read `pattern`")))?;
                if !re.is_match(text) {
                    return invalid(format!("{path} must match {}", re.as_str()));
                }
            }
        }
        Value::Number(n) => check_number(schema, n, path)?,
        Value::Bool(_) | Value::Null => {}
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/args_schema.rs"]
mod tests;
