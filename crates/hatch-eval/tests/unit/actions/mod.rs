use super::*;
use serde_json::json;

fn bundled() -> Value {
    let dir = crate::world::default_world_dir().with_file_name("bell-foundry");
    serde_json::from_str(&std::fs::read_to_string(dir.join(SPEC_FILE)).unwrap()).unwrap()
}

fn parse(spec: &Value) -> Result<()> {
    serde_json::from_value::<ActionsWorld>(spec.clone())?.validate()
}

/// The bundled spec with one place changed. A field the bundled world
/// leaves to its default is added.
fn changed(pointer: &str, value: Value) -> Value {
    let mut spec = bundled();
    let (parent, key) = pointer.rsplit_once('/').unwrap();
    match spec.pointer_mut(parent).unwrap_or_else(|| panic!("no {parent}")) {
        Value::Object(fields) => {
            fields.insert(key.into(), value);
        }
        other => panic!("{parent} is not an object: {other}"),
    }
    spec
}

#[test]
fn the_bundled_world_is_valid_and_names_the_switches_it_needs() {
    let spec = bundled();
    parse(&spec).unwrap();
    let world: ActionsWorld = serde_json::from_value(spec).unwrap();
    assert_eq!(
        world.protocols_needed(),
        Protocols { proposal_control: true, separate_operations: true }
    );
}

#[test]
fn a_spec_that_could_mislead_is_refused() {
    for (pointer, value, why) in [
        // The two tasks of a pair must agree that they are one.
        ("/tasks/0/pair", json!("mold-reading"), "a pair names"),
        ("/tasks/0/layer", json!(4), "layer is"),
        // A built-in tool must not be shadowed.
        ("/tasks/0/tools/0/name", json!("propose_email"), "taken"),
        ("/tasks/0/tools/0/name", json!("manage_proposal"), "taken"),
        // A read cannot carry a write's replies.
        ("/tasks/0/tools/1/rules/0/replies", json!([{"not_sent": "busy"}]), "does not fit"),
        ("/tasks/0/tools/1/rules/0/replies", json!([]), "needs replies"),
        ("/tasks/0/tools/1/granted", json!(true), "only a write"),
        // Setup must not depend on what is being compared.
        (
            "/tasks/0/turns/0/solution",
            json!([{"cancel": {"tool": "foundry_pour_request"}}]),
            "scripted turns only",
        ),
        // Arguments the tool itself would refuse.
        (
            "/tasks/0/turns/1/expect/operations/0/arguments/mass_kg",
            json!("heavy"),
            "arguments for",
        ),
        ("/tasks/0/turns/1/expect/operations/0/status", json!("done"), "status `done`"),
        // Nothing to fail on.
        ("/tasks/0/turns/1/expect", json!({"operations": []}), "an operation or an answer"),
        ("/tasks/0/turns/1/expect/answer", json!({"mentions": [[]]}), "an answer check"),
        ("/tasks/0/turns/1/expect", Value::Null, "the last turn"),
        // Numbers no answer could be compared with.
        ("/tasks/0/tools/1/rules/0/when", json!({"n": 1e300}), "too large"),
        (
            "/tasks/0/turns/1/expect/operations/0/arguments/mass_kg",
            serde_json::from_str("18446744073709551616").unwrap(),
            "too large",
        ),
        (
            "/tasks/0/turns/1/expect/operations/0/accept",
            json!({"mass_kg": [9_007_199_254_740_992.0]}),
            "too large",
        ),
        ("/tasks/0/turns/1/expect/answer", json!({"json": {"n": [1e300]}}), "too large"),
        // An unclear request without a reference question.
        ("/tasks/4/turns/1/solution", json!([]), "`clarify`"),
    ] {
        // For the reason meant, not for a slip in the example itself.
        let refused = parse(&changed(pointer, value.clone())).unwrap_err().to_string();
        assert!(refused.contains(why), "{pointer} = {value}: {refused}");
    }
}

#[test]
fn a_misspelt_field_is_an_error_not_a_default() {
    let mut spec = bundled();
    spec["tasks"][0]["turns"][1]["expects"] = json!({});
    assert!(parse(&spec).is_err());
}

#[test]
fn a_pair_passes_only_when_both_sides_do() {
    let world: ActionsWorld = serde_json::from_value(bundled()).unwrap();
    let results = |ok: bool| -> Vec<(TaskReport, Vec<Check>)> {
        world.tasks[..2]
            .iter()
            .enumerate()
            .map(|(index, task)| {
                let report = TaskReport {
                    id: task.id.clone(),
                    skeleton: task.skeleton.clone(),
                    layer: task.layer,
                    pair: task.pair.clone(),
                    model_interrupted: false,
                    severe: false,
                    turns: Vec::new(),
                };
                let check = crate::checks::Verdict::from(ok || index == 0).report("a", "");
                (report, vec![check])
            })
            .collect()
    };
    let report =
        |ok| ActionsReport::new(&world, "pipeline", String::new(), Usage::default(), results(ok));
    let passed = Tally { passed: 1, ..Default::default() };
    let failed = Tally { failed: 1, ..Default::default() };
    assert_eq!(report(true).pairs, passed);
    assert_eq!(report(false).pairs, failed);
    assert_eq!(report(true).skeletons, 1);
}
