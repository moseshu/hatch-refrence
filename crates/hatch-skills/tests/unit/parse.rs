use super::*;
use std::path::Path;

fn path() -> &'static Path {
    Path::new("skills/demo/SKILL.md")
}

fn valid() -> String {
    "---\nname: demo\ndescription: A demo skill.\ntools: [fs_read, memory_search]\n---\n# Demo\n\nDo things.\n"
        .to_string()
}

#[test]
fn parses_valid_skill() {
    let skill = parse_skill(&valid(), path()).unwrap();
    assert_eq!(skill.name, "demo");
    assert_eq!(skill.description, "A demo skill.");
    assert_eq!(skill.tools, ["fs_read", "memory_search"]);
    assert_eq!(skill.scope, "chat");
    assert_eq!(skill.version, "1");
    assert!(skill.body.contains("# Demo"));
    assert_eq!(skill.path, path());
}

#[test]
fn missing_opening_fence_rejected() {
    let err = parse_skill("name: demo\ndescription: x\n---\nBody\n", path()).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)));
    assert!(err.to_string().contains("must start with"));
}

#[test]
fn missing_closing_fence_rejected() {
    let err = parse_skill("---\nname: demo\ndescription: x\n", path()).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)));
    assert!(err.to_string().contains("no closing"));
}

#[test]
fn missing_name_rejected() {
    let err = parse_skill("---\ndescription: x\n---\nBody\n", path()).unwrap_err();
    assert!(err.to_string().contains("missing required key: name"));
}

#[test]
fn missing_description_rejected() {
    let err = parse_skill("---\nname: demo\n---\nBody\n", path()).unwrap_err();
    assert!(err
        .to_string()
        .contains("missing required key: description"));
}

#[test]
fn invalid_name_rejected() {
    for bad in ["has space", "has/slash", "has.dot", ""] {
        let text = format!("---\nname: {bad}\ndescription: x\n---\nBody\n");
        let err = parse_skill(&text, path()).unwrap_err();
        assert!(err.to_string().contains("invalid skill name"), "{bad:?}");
    }
}

#[test]
fn duplicate_key_rejected() {
    let err =
        parse_skill("---\nname: a\nname: b\ndescription: x\n---\nBody\n", path()).unwrap_err();
    assert!(err.to_string().contains("duplicate"));
    let err = parse_skill(
        "---\nname: a\ndescription: x\nscope: chat\nscope: agent\n---\nBody\n",
        path(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("duplicate"));
}

#[test]
fn empty_body_rejected() {
    let err = parse_skill("---\nname: demo\ndescription: x\n---\n", path()).unwrap_err();
    assert!(err.to_string().contains("empty body"));
    let err = parse_skill("---\nname: demo\ndescription: x\n---\n   \n", path()).unwrap_err();
    assert!(err.to_string().contains("empty body"));
}

#[test]
fn oversized_skill_rejected() {
    let mut text = valid();
    text.push_str(&"x".repeat(MAX_SKILL_BYTES));
    let err = parse_skill(&text, path()).unwrap_err();
    assert!(err.to_string().contains("exceeds"));
}

#[test]
fn exactly_max_bytes_accepted() {
    // Body padded so the whole file is exactly MAX_SKILL_BYTES.
    let mut text = valid();
    let pad = MAX_SKILL_BYTES - text.len();
    text.push_str(&"x".repeat(pad));
    assert_eq!(text.len(), MAX_SKILL_BYTES);
    assert!(parse_skill(&text, path()).is_ok());
}

#[test]
fn tools_bracket_and_comma_forms() {
    let bracket = parse_skill(
        "---\nname: a\ndescription: x\ntools: [fs_read, memory_search]\n---\nBody\n",
        path(),
    )
    .unwrap();
    assert_eq!(bracket.tools, ["fs_read", "memory_search"]);

    let comma = parse_skill(
        "---\nname: a\ndescription: x\ntools: fs_read, memory_search\n---\nBody\n",
        path(),
    )
    .unwrap();
    assert_eq!(comma.tools, ["fs_read", "memory_search"]);

    let single = parse_skill(
        "---\nname: a\ndescription: x\ntools: fs_read\n---\nBody\n",
        path(),
    )
    .unwrap();
    assert_eq!(single.tools, ["fs_read"]);

    let empty = parse_skill(
        "---\nname: a\ndescription: x\ntools: []\n---\nBody\n",
        path(),
    )
    .unwrap();
    assert!(empty.tools.is_empty());

    let absent = parse_skill("---\nname: a\ndescription: x\n---\nBody\n", path()).unwrap();
    assert!(absent.tools.is_empty());
}

#[test]
fn defaults_and_overrides() {
    let skill = parse_skill(
        "---\nname: a\ndescription: x\nscope: agent\nversion: 2\n---\nBody\n",
        path(),
    )
    .unwrap();
    assert_eq!(skill.scope, "agent");
    assert_eq!(skill.version, "2");
}

#[test]
fn description_with_colon_kept() {
    let skill = parse_skill(
        "---\nname: a\ndescription: Does x: and y\n---\nBody\n",
        path(),
    )
    .unwrap();
    assert_eq!(skill.description, "Does x: and y");
}

#[test]
fn crlf_file_parses() {
    let text = "---\r\nname: demo\r\ndescription: x\r\n---\r\nBody\r\n";
    let skill = parse_skill(text, path()).unwrap();
    assert_eq!(skill.name, "demo");
    assert_eq!(skill.body, "Body\r\n");
}
