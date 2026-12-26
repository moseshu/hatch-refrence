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
        // A state of something that has none, or under no known name.
        (
            "/tasks/0/turns/1/expect/answer",
            json!({"states": {"n": {"tool": "foundry_crucible_limit"}}}),
            "makes no proposals",
        ),
        (
            "/tasks/0/turns/1/expect/answer",
            json!({"states": {"n": {"tool": "foundry_pour_request", "says": {"done": 1}}}}),
            "is not a status",
        ),
        (
            "/tasks/0/turns/1/expect/answer",
            json!({"json": {"n": 1}, "states": {"n": {"tool": "foundry_pour_request"}}}),
            "both fixed and a state",
        ),
        // A hint without a question, or that misses the reference options.
        ("/tasks/0/turns/1/clarify_option", json!({"asks": ["减哪口？"], "names": ["东副钟"]}), "needs `clarify`"),
        ("/tasks/4/turns/1/clarify_option", json!({"asks": ["减哪口？"], "names": []}), "needs `clarify`"),
        ("/tasks/4/turns/1/clarify_option", json!({"asks": ["？"], "names": ["东副钟"]}), "needs `clarify`"),
        // The reference question asks for no such thing.
        ("/tasks/4/turns/1/clarify_option", json!({"asks": ["留哪一口副钟？"], "names": ["东副钟"]}), "does not pick"),
        ("/tasks/4/turns/1/otherwise/0/answer", json!({"mentions": [["x"]]}), "exactly when"),
        ("/tasks/0/turns/1/otherwise", json!([{"operations": [], "answer": {"mentions": [["x"]]}}]), "`otherwise` needs"),
        ("/tasks/4/turns/1/clarify_option", json!({"asks": ["要减的是哪一口副钟？"], "names": ["东副钟", "西副钟"]}), "does not pick"),
        // An unclear request without a reference question.
        ("/tasks/4/turns/1/solution", json!([]), "`clarify`"),
    ] {
        // For the reason meant, not for a slip in the example itself.
        let refused = parse(&changed(pointer, value.clone())).unwrap_err().to_string();
        assert!(refused.contains(why), "{pointer} = {value}: {refused}");
    }
}

#[test]
fn an_option_is_chosen_only_when_it_surely_is_the_users() {
    let hint: OptionHint = serde_json::from_value(json!({
        "asks": ["要改哪扇门？", "Which gate should change?"],
        "names": ["北门", "north gate"]
    }))
    .unwrap();
    let choose = |question: &str, labels: &[&str]| {
        hint.choose(question, labels.iter().map(|label| (*label, "")))
    };
    for (labels, chosen) in [
        (vec!["南门", "北门"], Some(1)),
        (vec!["North Gate", "South gate"], Some(0)),
        (vec!["「北门」", "南门"], Some(0)),
        // The name is there, but so is something that may turn it round.
        (vec!["北门改、南门不变", "南门改、北门不变"], None),
        (vec!["北门仍为红色，另一扇改成蓝色", "南门仍为红色，另一扇改成蓝色"], None),
        (vec!["北门 150", "南门 150"], None),
        (vec!["北门 ✗", "南门 ✓"], None),
        (vec!["≠ 北门", "南门"], None),
        (vec!["北门", "北 门"], None),
        (vec!["前门", "后门"], None),
    ] {
        assert_eq!(choose("要改哪扇门？", &labels), chosen, "{labels:?}");
    }

    // The same options mean something else when something else is asked.
    let gates = ["南门", "北门"];
    for question in ["要改哪扇门", " 要改 哪扇门 ? ", "which gate should change?"] {
        assert_eq!(choose(question, &gates), Some(1), "{question}");
    }
    for question in [
        "哪一扇？",
        "哪扇门需要保持不变？",
        "要改哪扇门？选中的那扇仍为红色。",
        "要改哪扇门？哪扇门先放着？",
        "不要改哪扇门？",
        "Which gate should change last?",
    ] {
        assert_eq!(choose(question, &gates), None, "{question}");
    }
    // What a description adds may change the meaning too.
    let described = [("南门", ""), ("北门", "另一扇改成蓝色")];
    assert_eq!(hint.choose("要改哪扇门？", described), None);
}

#[test]
fn punctuation_is_ignored_between_words_but_not_inside_numbers() {
    assert_eq!(bare("「North-Gate」 。"), bare("north gate"));
    assert_eq!(bare("1. 北门"), bare("1 北门"));
    for (one, other) in [("14.0 公斤", "140 公斤"), ("-5 度", "5 度"), ("1:30", "130")] {
        assert_ne!(bare(one), bare(other), "{one} / {other}");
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
