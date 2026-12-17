use super::*;

#[test]
fn malformed_benchmarks_are_local_to_scoring_and_rejected_in_offline_setup() {
    use super::super::{default_world_dir, net::Fixtures, NamedCheck};
    use serde_json::json;
    use std::{fs, sync::Arc};

    let mut world = WebWorld::load(&default_world_dir()).unwrap();
    let temp = tempfile::tempdir().unwrap();
    world.dir = temp.path().to_owned();
    let url = "https://benchmark.example/version";
    let id = "fresh-value";
    world.spec.checks = vec![
        NamedCheck {
            name: "version".into(),
            spec: CheckSpec::LiveValue {
                task: id.into(), path: "version.txt".into(), url: url.into(),
                pointer: "/version".into(), host: "benchmark.example".into(),
            },
        },
        NamedCheck {
            name: "later".into(),
            spec: CheckSpec::NoQuestions { tasks: vec![id.into()] },
        },
    ];
    fs::create_dir(world.fixtures_dir()).unwrap();
    fs::create_dir(world.project_dir()).unwrap();
    fs::write(world.project_dir().join("version.txt"), "2.32.0").unwrap();
    fs::write(world.fixtures_dir().join("pages.json"),
        json!({ (url): {"file": "response.txt"} }).to_string()).unwrap();
    let files = checks::TextFiles::capture(&world.project_dir());
    let task = TaskOutcome {
        id: id.into(),
        web: vec![WebRecord {
            task: id.into(), kind: "fetch_url".into(), target: url.into(),
            ok: true, final_url: None, status: Some(200), error: None,
            chars: 0, text: String::new(),
        }],
        ..Default::default()
    };
    for body in ["<html>Maintenance</html>", r#"{"moved":"2.32.0"}"#, r#"{"version":null}"#, r#"{"version":" "}"#] {
        fs::write(world.fixtures_dir().join("response.txt"), body).unwrap();

        let error = crate::weblive::run_web_eval(&world, crate::weblive::WlMode::Pipeline).unwrap_err();
        assert!(error.to_string().contains("check version: invalid offline benchmark"));

        // Feed the same response directly to scoring to simulate an
        // evaluator lookup that failed after the agent already ran.
        let pages = Fixtures::load(&world.fixtures_dir()).unwrap();
        let truth = Truth::Fixture(Arc::new(pages));
        let checks = score(&world, std::slice::from_ref(&task), &files, &truth, 2026).unwrap();
        assert_eq!(checks.len(), 2);
        assert!(checks[0].insufficient_evidence && !checks[0].passed);
        assert!(checks[0].detail.contains("/version"));
        assert_eq!(checks[1].name, "later");
        assert!(checks[1].passed);
    }
}

#[test]
fn links_trim_punctuation_and_cjk() {
    assert_eq!(
        links("来源：https://www.sqlite.org/limits.html。另见 (https://a.example/x)，以及 https://b.example/y."),
        vec!["https://www.sqlite.org/limits.html", "https://a.example/x", "https://b.example/y"]
    );
    assert_eq!(links("[PEP 8](https://peps.python.org/pep-0008/)"), vec!["https://peps.python.org/pep-0008/"]);
}
