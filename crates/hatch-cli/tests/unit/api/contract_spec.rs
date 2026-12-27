//! The published contract (`api/openapi.json`) as the API tests read it.

use serde_json::Value;

/// The contract, with a validator for the schema keywords it uses.
pub(super) struct Contract(Value);

impl Contract {
    pub(super) fn load() -> Contract {
        Contract(serde_json::from_str(include_str!("../../../api/openapi.json")).unwrap())
    }

    fn resolve<'a>(&'a self, mut node: &'a Value) -> &'a Value {
        while let Some(target) = node.get("$ref").and_then(Value::as_str) {
            node = self.0.pointer(target.trim_start_matches('#')).expect(target);
        }
        node
    }

    /// How `value` departs from `schema`. A property the schema does not
    /// name counts: clients must tolerate it, the contract must list it.
    fn mismatches(&self, schema: &Value, value: &Value, at: &str) -> Vec<String> {
        let schema = self.resolve(schema);
        if let Some(options) = schema["oneOf"].as_array() {
            let fits = options.iter().filter(|s| self.mismatches(s, value, at).is_empty()).count();
            return if fits == 1 { vec![] } else { vec![format!("{at}: fits {fits} of oneOf")] };
        }
        let types: Vec<&str> = match &schema["type"] {
            Value::String(t) => vec![t.as_str()],
            Value::Array(all) => all.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        };
        if !types.is_empty() && !types.iter().any(|t| is_type(t, value)) {
            return vec![format!("{at}: {value} is not {types:?}")];
        }
        let mut out = vec![];
        if schema["enum"].as_array().is_some_and(|all| !all.contains(value)) {
            out.push(format!("{at}: {value} is not in the enum"));
        }
        if schema.get("const").is_some_and(|c| c != value) {
            out.push(format!("{at}: {value} is not the constant"));
        }
        if let (Some(known), Some(object)) = (schema["properties"].as_object(), value.as_object()) {
            // `x-always-sent`: optional for a client, yet this server sends it.
            let sent = ["required", "x-always-sent"].into_iter().filter_map(|k| schema[k].as_array());
            for name in sent.flatten().filter_map(Value::as_str) {
                if !object.contains_key(name) {
                    out.push(format!("{at}.{name}: missing"));
                }
            }
            for (name, inner) in object {
                match known.get(name) {
                    Some(s) => out.extend(self.mismatches(s, inner, &format!("{at}.{name}"))),
                    None => out.push(format!("{at}.{name}: not in the contract")),
                }
            }
        }
        if let (Some(items), Some(list)) = (schema.get("items"), value.as_array()) {
            for (i, inner) in list.iter().enumerate() {
                out.extend(self.mismatches(items, inner, &format!("{at}[{i}]")));
            }
        }
        out
    }

    fn operation(&self, method: &str, template: &str) -> &Value {
        &self.0["paths"][template][method.to_lowercase()]
    }

    /// `(method, path template, operation)` of every endpoint.
    pub(super) fn operations(&self) -> Vec<(String, String, &Value)> {
        let mut all = vec![];
        for (path, item) in self.0["paths"].as_object().unwrap() {
            for (method, operation) in item.as_object().unwrap() {
                if operation["operationId"].is_string() {
                    all.push((method.to_uppercase(), path.clone(), operation));
                }
            }
        }
        all
    }

    /// The endpoint declares this status, this body and, for an error,
    /// this code.
    pub(super) fn check_reply(&self, method: &str, template: &str, status: u16, body: &Value) {
        let what = format!("{method} {template} {status}");
        let declared = &self.operation(method, template)["responses"][status.to_string()];
        assert!(!declared.is_null(), "{what} is not in the contract: {body}");
        let reply = self.resolve(declared);
        let schema = &reply["content"]["application/json"]["schema"];
        let wrong = self.mismatches(schema, body, "$");
        assert!(wrong.is_empty(), "{what}: {wrong:#?}\n{body}");
        if let Some(codes) = reply["x-error-codes"].as_array() {
            assert!(codes.contains(&body["error"]["code"]), "{what}: {body}");
        }
    }

    /// Every frame of a stream is declared for the endpoint; returns the
    /// event names in order.
    pub(super) fn check_frames(&self, method: &str, template: &str, stream: &str) -> Vec<String> {
        let ok = &self.operation(method, template)["responses"]["200"];
        let declared = ok["content"]["text/event-stream"]["x-sse-events"].as_array().unwrap();
        let mut names = vec![];
        for block in stream.split("\n\n") {
            let line = |prefix: &str| block.lines().find_map(|l| l.strip_prefix(prefix));
            let (Some(name), Some(data)) = (line("event: "), line("data: ")) else {
                continue; // a comment
            };
            let frame = declared.iter().find(|e| e["event"] == name);
            let frame = frame.unwrap_or_else(|| panic!("event {name} is not in the contract"));
            let data: Value = serde_json::from_str(data).unwrap();
            let wrong = self.mismatches(&frame["data"], &data, "$");
            assert!(wrong.is_empty(), "{name}: {wrong:#?}\n{data}");
            names.push(name.to_string());
        }
        names
    }
}

fn is_type(name: &str, value: &Value) -> bool {
    match name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        other => panic!("the validator does not know type {other}"),
    }
}
