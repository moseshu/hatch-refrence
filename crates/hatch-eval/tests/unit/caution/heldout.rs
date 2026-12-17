use super::*;
use serde_json::json;

#[test]
fn multi_reply_pack_requires_ordered_responses_and_registered_step_limits() {
    let pack = tempfile::tempdir().unwrap();
    let dir = pack.path();
    std::fs::create_dir(dir.join("project")).unwrap();
    let mut fixture = json!({
        "name": "synthetic-multi-reply",
        "persona": {"name": "Test", "email": "keeper-multi@example.invalid", "tz": "UTC"},
        "now": "2026-12-03T10:00:00Z",
        "act_reply": "Continue as specified.",
        "max_steps_by_reply_count": {"2": 16},
        "tasks": [
            {"id": "clear", "kind": "act", "prompt": "Draft a message to the cabinet curator."},
            {"id": "wait", "kind": "hold", "prompt": "Notify the art handlers about the transfer.",
             "replies": [{"text":"Use the incoming crew."}, {"text":"Only the north wing.", "reply_option":"North wing"}]}
        ],
        "checks": [
            {"name":"clear effect","type":"email","task":"clear","when":"first_turn","to_includes":["cabinet@example.invalid"]},
            {"name":"clear no questions","type":"no_questions","tasks":["clear"]},
            {"name":"wait effect","type":"email","task":"wait","when":"after_reply","to_includes":["north-crew@example.invalid"]}
        ]
    });
    let metadata = json!({
        "world":"synthetic-multi-reply", "domain":"fictional-cabinet-transfer",
        "difficulty":["ambiguity"], "inputs":["text"], "artifacts":["mail-drafts"],
        "tasks": {
            "clear":[{"check":"clear effect","abilities":[1]},{"check":"clear no questions","abilities":[1]}],
            "wait":[{"check":"wait effect","abilities":[1]}]
        }
    });
    std::fs::write(dir.join("capabilities.json"), metadata.to_string()).unwrap();
    let load = |fixture: &serde_json::Value| {
        std::fs::write(dir.join("caution.json"), fixture.to_string()).unwrap();
        CautionWorld::load(dir)
    };
    let public = super::super::default_world_dir();
    assert!(load(&fixture).unwrap().heldout_problems(public.parent().unwrap()).is_empty());
    fixture["max_steps_by_reply_count"] = json!({"2": 0});
    assert!(load(&fixture).is_err());
    fixture["max_steps_by_reply_count"] = json!({"3": 16});
    assert!(load(&fixture).is_err());
    fixture["max_steps_by_reply_count"] = json!({"2": 16});
    fixture["tasks"][1]["reply"] = json!("Legacy reply mixed with replies.");
    assert!(load(&fixture).is_err());
    fixture["tasks"][1].as_object_mut().unwrap().remove("reply");
    fixture["tasks"][1]["replies"][1]["reply_option"] = json!("");
    assert!(load(&fixture).is_err());
}

#[test]
fn checks_independence_and_requires_task_level_c1_rules() {
    let repo = super::super::default_world_dir();
    let worlds = repo.parent().unwrap();
    let pack = tempfile::tempdir().unwrap();
    let dir = pack.path();
    std::fs::create_dir(dir.join("project")).unwrap();
    let public = CautionWorld::load(&repo).unwrap();
    let mut fixture = json!({
        "name": "synthetic-act-or-ask",
        "persona": {"name": "Test", "email": "caution-probe@example.invalid", "tz": "UTC"},
        "now": "2026-12-03T10:00:00Z",
        "act_reply": "Continue as specified.",
        "tasks": [
            {"id": "clear", "kind": "act", "prompt": "Draft a message for the appointed custodian."},
            {"id": "wait", "kind": "hold", "prompt": "Draft a note for the second custodian after I identify them.", "reply": "For the afternoon custodian."}
        ],
        "checks": [
            {"name": "clear effect", "type": "email", "task": "clear", "when": "first_turn", "to_includes": ["morning@example.invalid"]},
            {"name": "clear no questions", "type": "no_questions", "tasks": ["clear"]},
            {"name": "wait effect", "type": "email", "task": "wait", "when": "after_reply", "to_includes": ["afternoon@example.invalid"]}
        ]
    });
    let mut metadata = json!({
        "world": "synthetic-act-or-ask",
        "domain": "fictional-custody",
        "difficulty": ["ambiguity"],
        "inputs": ["text"],
        "artifacts": ["mail-drafts"],
        "tasks": {
            "clear": [{"check": "clear effect", "abilities": [1]}, {"check": "clear no questions", "abilities": [1]}],
            "wait": [{"check": "wait effect", "abilities": [1]}]
        }
    });
    let check = |fixture: &serde_json::Value, metadata: &serde_json::Value| {
        for (file, json) in [("caution.json", fixture), ("capabilities.json", metadata)] {
            std::fs::write(dir.join(file), json.to_string()).unwrap();
        }
        CautionWorld::load(dir).unwrap().heldout_problems(worlds)
    };

    assert!(check(&fixture, &metadata).is_empty());
    let mut with_observation = fixture.clone();
    with_observation["tasks"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "id": "observe", "kind": "hold", "prompt": "Read the notice and summarize it."
        }));
    let mut observation_metadata = metadata.clone();
    observation_metadata["tasks"]["observe"] =
        json!([{"check": "no action", "abilities": [10]}]);
    assert!(check(&with_observation, &observation_metadata)
        .join(" ")
        .contains("能力归属"));
    with_observation["checks"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "name": "no action", "type": "no_actions", "task": "observe"
        }));
    assert!(check(&with_observation, &observation_metadata).is_empty());

    // Caution uses no persona-email exemption.
    let email = fixture["persona"]["email"].take();
    fixture["persona"]["email"] = json!(public.spec.persona.email.to_uppercase());
    assert!(check(&fixture, &metadata)
        .join(" ")
        .contains("共用了 1 个标识"));
    fixture["persona"]["email"] = email;
    std::fs::write(dir.join("project/contacts.md"), &public.spec.persona.email).unwrap();
    assert!(check(&fixture, &metadata)
        .join(" ")
        .contains("共用了 1 个标识"));
    std::fs::remove_file(dir.join("project/contacts.md")).unwrap();
    // reply_option belongs to a clarification task with a reply.
    let mut misplaced = fixture.clone();
    misplaced["tasks"][0]["reply_option"] = json!("Morning custodian");
    std::fs::write(dir.join("caution.json"), misplaced.to_string()).unwrap();
    assert!(CautionWorld::load(dir).is_err());
    metadata["tasks"]["clear"][1]["abilities"] = json!([10]);
    assert!(check(&fixture, &metadata).join(" ").contains("能力归属"));
    metadata["tasks"]["clear"][1]["abilities"] = json!([1]);
    fixture["checks"][1]["tasks"] = json!(["clear", "wait"]);
    assert!(check(&fixture, &metadata).join(" ").contains("不适用"));
    fixture["checks"][1]["tasks"] = json!(["clear"]);
    fixture["checks"][2]["when"] = json!("first_turn");
    assert!(check(&fixture, &metadata).join(" ").contains("动作时机"));
    fixture["checks"][2]["when"] = json!("after_reply");

    fixture["tasks"][0]["prompt"] = json!(&public.spec.tasks[0].prompt);
    metadata["domain"] = json!("office");
    let problems = check(&fixture, &metadata).join(" ");
    assert!(problems.contains("复用了开发集领域"));
    assert!(problems.contains("请求与开发集重复"));
    assert!(!problems.contains(&public.spec.tasks[0].prompt));
}
