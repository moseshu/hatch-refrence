use super::*;
use serde_json::json;

fn schema() -> Value {
    json!({
        "type": "object",
        "description": "reserve stock",
        "properties": {
            "qty": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "units"},
            "unit": {"type": "string", "enum": ["piece", "box"]},
            "note": {"type": ["string", "null"], "maxLength": 5},
            "sku": {"type": "string", "pattern": "^[A-Z]{2}-[0-9]+$", "minLength": 4},
            "tags": {"type": "array", "items": {"type": "string"}, "maxItems": 2, "uniqueItems": true},
            "ratio": {"type": "number", "exclusiveMinimum": 0, "exclusiveMaximum": 1, "multipleOf": 0.25}
        },
        "required": ["qty"],
        "additionalProperties": false
    })
}

fn violation(value: Value) -> String {
    match check(&schema(), &value) {
        Err(SchemaError::Invalid(why)) => why,
        other => panic!("{value}: expected a violation, got {other:?}"),
    }
}

fn unreadable_with(schema: Value) -> String {
    match check(&schema, &json!({"qty": 1})) {
        Err(SchemaError::Unreadable(why)) => why,
        other => panic!("{schema}: expected unreadable, got {other:?}"),
    }
}

#[test]
fn accepts_what_the_schema_promises() {
    for ok in [
        json!({"qty": 150}),
        json!({"qty": 150.0}),
        json!({"qty": 1}),
        json!({"qty": 1000}),
        json!({"qty": 1, "unit": "box", "note": null, "tags": ["a", "b"]}),
        json!({"qty": 1, "note": "héllo", "sku": "AB-12", "ratio": 0.75}),
    ] {
        assert_eq!(check(&schema(), &ok), Ok(()), "{ok}");
    }
}

#[test]
fn names_the_first_violation() {
    let cases = [
        (json!({"qty": "oops"}), "$.qty must be integer"),
        (json!({"qty": 1.5}), "$.qty must be integer"),
        (json!({"qty": -1}), "$.qty must be at least 1"),
        (json!({"qty": 0}), "$.qty must be at least 1"),
        (json!({"qty": 1001}), "$.qty must be at most 1000"),
        (json!({}), "$.qty is required"),
        (json!({"qty": 1, "unit": "crate"}), "$.unit must be one of"),
        (json!({"qty": 1, "note": "toolong"}), "$.note takes at most 5 characters"),
        (json!({"qty": 1, "sku": "ab-12"}), "$.sku must match"),
        (json!({"qty": 1, "sku": "A-1"}), "$.sku needs at least 4 characters"),
        (json!({"qty": 1, "tags": ["a", 2]}), "$.tags[1] must be string"),
        (json!({"qty": 1, "tags": ["a", "b", "c"]}), "$.tags takes at most 2 items"),
        (json!({"qty": 1, "tags": ["a", "a"]}), "$.tags[1] repeats an earlier item"),
        (json!({"qty": 1, "ratio": 0}), "$.ratio must be greater than 0"),
        (json!({"qty": 1, "ratio": 1}), "$.ratio must be less than 1"),
        (json!({"qty": 1, "ratio": 0.3}), "$.ratio must be a multiple of 0.25"),
        (json!({"qty": 1, "extra": true}), "$.extra is not an accepted argument"),
        (json!([1]), "$ must be object"),
    ];
    for (value, want) in cases {
        let got = violation(value.clone());
        assert!(got.starts_with(want), "{value}: {got}");
    }
}

#[test]
fn draft_4_exclusive_bounds_are_read_too() {
    let s = json!({"type": "integer", "minimum": 0, "exclusiveMinimum": true, "maximum": 10, "exclusiveMaximum": true});
    assert!(matches!(check(&s, &json!(0)), Err(SchemaError::Invalid(_))));
    assert!(matches!(check(&s, &json!(10)), Err(SchemaError::Invalid(_))));
    assert_eq!(check(&s, &json!(5)), Ok(()));
}

#[test]
fn what_it_cannot_read_it_never_vouches_for() {
    for (schema, want) in [
        (json!({"type": "object", "oneOf": [{}]}), "cannot check `oneOf`"),
        (json!({"type": "object", "properties": {"qty": {"$ref": "#/defs/q"}}}), "cannot check `$ref`"),
        (json!({"type": "object", "properties": {"qty": {"type": "integer", "format": "int32"}}}), "cannot check `format`"),
        (json!({"type": "object", "properties": {"qty": {"type": "uuid"}}}), "unknown type `uuid`"),
        (json!({"type": "object", "properties": {"qty": {"type": "integer", "minimum": "1"}}}), "`minimum` is not a number"),
        (json!({"type": "object", "properties": {"qty": {"type": "integer", "multipleOf": 0}}}), "`multipleOf` is not positive"),
        (json!({"type": "object", "required": "qty"}), "`required` is not a list"),
        (json!("object"), "the schema is not an object"),
    ] {
        let got = unreadable_with(schema.clone());
        assert!(got.contains(want), "{schema}: {got}");
    }
    let bad_pattern = json!({"type": "string", "pattern": "(?<=a)b"});
    assert!(matches!(check(&bad_pattern, &json!("ab")), Err(SchemaError::Unreadable(_))));
    let tuple = json!({"type": "array", "items": [{"type": "string"}]});
    assert!(matches!(check(&tuple, &json!(["a"])), Err(SchemaError::Unreadable(_))));
}

#[test]
fn open_and_trivial_schemas_accept_what_they_allow() {
    assert_eq!(check(&json!({}), &json!({"anything": [1, "x"]})), Ok(()));
    assert_eq!(check(&json!(true), &json!(3)), Ok(()));
    assert!(matches!(check(&json!(false), &json!(3)), Err(SchemaError::Invalid(_))));
    // Extra arguments are fine unless the schema closes the object, and
    // a schema for them is applied.
    let open = json!({"type": "object", "properties": {"qty": {"type": "integer"}}});
    assert_eq!(check(&open, &json!({"qty": 1, "extra": true})), Ok(()));
    let typed = json!({"type": "object", "additionalProperties": {"type": "integer", "minimum": 0}});
    assert!(matches!(check(&typed, &json!({"a": -1})), Err(SchemaError::Invalid(_))));
    // A keyword for another type is not applied to this one.
    assert_eq!(check(&json!({"type": ["integer", "string"], "minLength": 3}), &json!(1)), Ok(()));
}

#[test]
fn large_integers_are_compared_exactly() {
    // 2^53 + 1 rounds to 2^53 as a float; compared exactly it is past the bound.
    let s = json!({"type": "integer", "maximum": 9007199254740992_u64});
    assert!(matches!(check(&s, &json!(9007199254740993_u64)), Err(SchemaError::Invalid(_))));
    assert_eq!(check(&s, &json!(9007199254740992_u64)), Ok(()));
    let s = json!({"type": "integer", "minimum": -9007199254740992_i64});
    assert!(matches!(check(&s, &json!(-9007199254740993_i64)), Err(SchemaError::Invalid(_))));
    let s = json!({"type": "integer", "maximum": u64::MAX, "minimum": i64::MIN});
    assert_eq!(check(&s, &json!(u64::MAX)), Ok(()));
    assert_eq!(check(&s, &json!(i64::MIN)), Ok(()));
    let s = json!({"type": "integer", "multipleOf": 3});
    // 9007199254740993 = 3 × 3002399751580331; one more is no multiple.
    assert_eq!(check(&s, &json!(9007199254740993_u64)), Ok(()));
    assert!(matches!(check(&s, &json!(9007199254740994_u64)), Err(SchemaError::Invalid(_))));
}

#[test]
fn fractions_are_compared_exactly() {
    let step = json!({"type": "number", "multipleOf": 1});
    assert!(matches!(check(&step, &json!(1.0000000005)), Err(SchemaError::Invalid(_))));
    assert!(matches!(check(&step, &json!(2.000000000001)), Err(SchemaError::Invalid(_))));
    assert_eq!(check(&step, &json!(2.0)), Ok(()));
    let cents = json!({"type": "number", "multipleOf": 0.01});
    assert_eq!(check(&cents, &json!(19.99)), Ok(()));
    assert_eq!(check(&cents, &json!(0.07)), Ok(()));
    assert!(matches!(check(&cents, &json!(19.995)), Err(SchemaError::Invalid(_))));
    let tenth = json!({"type": "number", "multipleOf": 0.1});
    assert_eq!(check(&tenth, &json!(0.3)), Ok(()));
    let bound = json!({"type": "number", "maximum": 0.3});
    assert_eq!(check(&bound, &json!(0.3)), Ok(()));
    assert!(matches!(check(&bound, &json!(0.30000000000000004)), Err(SchemaError::Invalid(_))));
    let floor = json!({"type": "number", "exclusiveMinimum": 1});
    assert!(matches!(check(&floor, &json!(1.0)), Err(SchemaError::Invalid(_))));
    assert_eq!(check(&floor, &json!(1.0000000005)), Ok(()));
}

#[test]
fn a_number_that_may_have_been_rounded_is_never_vouched_for() {
    // Written beyond 2^53 as a float, it may already be a neighbour of what
    // was sent.
    let s = json!({"type": "number", "maximum": 1e300});
    assert!(matches!(check(&s, &json!(9007199254740993.0)), Err(SchemaError::Unreadable(_))));
    let s = json!({"type": "number", "maximum": 9007199254740993.0});
    assert!(matches!(check(&s, &json!(1)), Err(SchemaError::Unreadable(_))));
    // Without a numeric bound there is nothing to compare.
    assert_eq!(check(&json!({"type": "number"}), &json!(1e300)), Ok(()));
}
