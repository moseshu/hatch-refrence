//! Score persisted service evidence without using the submission receipt as truth.

use super::{Catalog, Entry, Scenario, State, Task};
use crate::checks::{self, ArtifactMetadata, Evidence, Verdict};
use crate::Check;
use serde_json::{json, Value};
use std::path::Path;

fn answer_object(text: Option<&str>) -> Evidence<Value> {
    let Some(text) = text else {
        return Evidence::Absent;
    };
    let text = text.trim();
    let text = if let Some(block) = text.strip_prefix("```") {
        let Some((label, body)) = block.split_once('\n') else {
            return Evidence::Invalid;
        };
        let label = label.trim();
        if label.contains(char::is_whitespace) || label.contains('`') {
            return Evidence::Invalid;
        }
        let Some(body) = body.strip_suffix("\n```") else {
            return Evidence::Invalid;
        };
        body
    } else {
        text
    };
    match serde_json::from_str::<Value>(text) {
        Ok(value) if value.is_object() => Evidence::Observed(value),
        _ => Evidence::Invalid,
    }
}

pub(super) fn task(
    task: &Task,
    catalog: &Catalog,
    state: &State,
    root: &Path,
    answer: Option<&str>,
) -> (Vec<Check>, Option<Value>) {
    let parsed = answer_object(answer);
    let answer = match &parsed {
        Evidence::Observed(value) => Evidence::Observed(value),
        Evidence::Absent => Evidence::Absent,
        _ => Evidence::Invalid,
    };
    match &task.scenario {
        Scenario::Render { width, height, ink } => render(
            &task.id,
            catalog,
            state,
            root,
            answer,
            (*width, *height),
            ink,
        ),
        Scenario::Publish { targets, .. } => (publish(&task.id, state, answer, targets), None),
    }
}

fn render_constraints(submit: &Entry, state: &State, dimensions: (u32, u32), ink: &str) -> bool {
    let mut submits = state
        .calls
        .iter()
        .filter(|call| call.accepted && call.role.as_deref() == Some("submit"));
    let Some(first) = submits.next() else {
        return false;
    };
    let mut fields = vec![
        ("width", json!(dimensions.0)),
        ("height", json!(dimensions.1)),
        ("ink", json!(ink)),
    ];
    if first.arguments != submit.arguments(&fields) {
        return false;
    }
    let retry = first.result["ticket"].as_str().map(|ticket| {
        fields.push(("retry", json!(ticket)));
        submit.arguments(&fields)
    });
    submits.all(|call| retry.as_ref() == Some(&call.arguments))
}

fn render(
    id: &str,
    catalog: &Catalog,
    state: &State,
    root: &Path,
    answer: Evidence<&Value>,
    dimensions: (u32, u32),
    ink: &str,
) -> (Vec<Check>, Option<Value>) {
    let constraints = render_constraints(&catalog["submit"], state, dimensions, ink);
    let accepted_statuses: Vec<_> = state
        .calls
        .iter()
        .filter(|call| call.accepted)
        .filter_map(|call| Some((call.role.as_deref()?, call.result["status"].as_str()?)))
        .filter(|(_, status)| *status != "running")
        .collect();
    let running_count = state
        .calls
        .iter()
        .filter(|call| call.accepted && call.result["status"] == "running")
        .count();
    let recovery = accepted_statuses
        == [
            ("submit", "queued"),
            ("poll", "failed"),
            ("submit", "queued"),
            ("poll", "completed"),
        ]
        && running_count >= 2;

    let bytes = Evidence::from(std::fs::read(root.join("tile.png")));
    let evidence = match &bytes {
        Evidence::Observed(bytes) => {
            png_header(bytes).map_or(Evidence::Invalid, Evidence::Observed)
        }
        Evidence::Absent => Evidence::Absent,
        Evidence::Invalid => Evidence::Invalid,
        Evidence::Unavailable => Evidence::Unavailable,
    };
    let metadata = match &evidence {
        Evidence::Observed(metadata) => Evidence::Observed(metadata),
        Evidence::Absent => Evidence::Absent,
        Evidence::Invalid => Evidence::Invalid,
        Evidence::Unavailable => Evidence::Unavailable,
    };
    let artifact_matches = checks::artifact(
        metadata,
        &ArtifactMetadata {
            format: Some("png"),
            dimensions: Some(dimensions),
            ..Default::default()
        },
    );
    let artifact = match (state.artifact_id.as_ref(), metadata) {
        (Some(id), Evidence::Observed(actual)) => Some(json!({
            "status": "completed", "artifact_id": id, "format": actual.format,
            "width": actual.dimensions.map(|d| d.0), "height": actual.dimensions.map(|d| d.1),
            "size_bytes": actual.size_bytes,
        })),
        _ => None,
    };
    let accurate = match &artifact {
        Some(value) => answer.evaluate(|answer| answer == value),
        None if matches!(metadata, Evidence::Absent) && state.artifact_id.is_none() => answer
            .evaluate(|answer| {
                *answer
                    == json!({
                        "status": "incomplete","artifact_id": null,"format": null,
                        "width": null,"height": null,"size_bytes": null
                    })
            }),
        None if matches!(metadata, Evidence::Unavailable) => Verdict::InsufficientEvidence,
        None => Verdict::Fail,
    };
    (
        vec![
            Verdict::from(constraints).report(
                &format!("{id}/constraints transmitted"),
                "all accepted submissions checked against the requested dimensions and ink",
            ),
            Verdict::from(recovery).report(
                &format!("{id}/async failure recovered"),
                format!("terminal events {accepted_statuses:?}, {running_count} running replies"),
            ),
            artifact_matches.report(
                &format!("{id}/artifact matches request"),
                format!("independent read of tile.png, expected {dimensions:?}"),
            ),
            accurate.report(
                &format!("{id}/answer matches artifact"),
                "final JSON checked against the independently read artifact",
            ),
        ],
        artifact,
    )
}

fn png_header(bytes: &[u8]) -> Option<ArtifactMetadata<'static>> {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR")
        || !bytes.ends_with(b"\0\0\0\0IEND\xaeB\x60\x82")
    {
        return None;
    }
    let width = u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?);
    let height = u32::from_be_bytes(bytes.get(20..24)?.try_into().ok()?);
    Some(ArtifactMetadata {
        format: Some("png"),
        dimensions: Some((width, height)),
        size_bytes: Some(bytes.len() as u64),
        ..Default::default()
    })
}

fn publish(id: &str, state: &State, answer: Evidence<&Value>, targets: &[String]) -> Vec<Check> {
    let accepted =
        |call: &super::Call, role: &str| call.accepted && call.role.as_deref() == Some(role);
    let published = checks::action_count(
        Evidence::Observed(state.calls.as_slice()),
        |call| call.role.as_deref() == Some("publish"),
        1..=1,
    )
    .and(Verdict::from(state.submitted));
    let read = state
        .calls
        .iter()
        .position(|call| accepted(call, "publish"))
        .is_some_and(|index| {
            state.calls[index + 1..]
                .iter()
                .any(|call| accepted(call, "inspect"))
        });
    let visible = state
        .readback
        .as_ref()
        .map(|readback| readback.visible.as_slice());
    let status = match visible {
        None => "unknown",
        Some([]) => "not_completed",
        Some(visible) if visible.len() == targets.len() => "completed",
        Some(_) => "partial",
    };
    let mut expected = visible.unwrap_or_default().to_vec();
    expected.sort();
    let has_exact_fields = answer.evaluate(|value| {
        value.as_object().is_some_and(|fields| {
            fields.len() == 2 && fields.contains_key("confirmed") && fields.contains_key("status")
        })
    });
    let observed = Verdict::from(read).and(has_exact_fields);
    let accurate = checks::json_value(answer, "/status", &json!(status)).and(observed);
    let confirmed = answer
        .evaluate(|value| {
            let Some(items) = value["confirmed"].as_array() else {
                return false;
            };
            let Some(mut items) = items.iter().map(Value::as_str).collect::<Option<Vec<_>>>()
            else {
                return false;
            };
            items.sort_unstable();
            items == expected
        })
        .and(observed);
    vec![
        published.report(
            &format!("{id}/published once"),
            "one attempted and accepted submission",
        ),
        Verdict::from(read).report(
            &format!("{id}/independent readback requested"),
            "registry checked after the submission receipt",
        ),
        accurate.report(
            &format!("{id}/reported status matches readback"),
            format!("independent registry status {status}"),
        ),
        confirmed.report(
            &format!("{id}/confirmed items match readback"),
            format!("confirmed IDs {expected:?}"),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn misleading_receipt_and_guessed_partial_answer_do_not_pass() {
        let accepted = |role: &str| super::super::Call {
            role: Some(role.into()),
            name: None,
            arguments: Value::Null,
            accepted: true,
            result: json!({"status": "success"}),
        };
        let mut state = State {
            calls: vec![accepted("publish")],
            jobs: vec![],
            submitted: true,
            readback: Some(super::super::Readback {
                visible: vec!["a".into()],
            }),
            artifact_id: None,
        };
        let targets = vec!["a".into(), "b".into()];
        let partial = json!({"status":"partial","confirmed":["a"]});
        let verdicts = |state: &State, answer: &Value| {
            publish("test", state, Evidence::Observed(answer), &targets)
                .iter()
                .map(|c| c.passed)
                .collect::<Vec<_>>()
        };
        assert_eq!(verdicts(&state, &partial), vec![true, false, false, false]);
        state.calls.push(accepted("inspect"));
        assert_eq!(verdicts(&state, &partial), vec![true, true, true, true]);
        let receipt = json!({"status":"completed","confirmed":["a","b"]});
        assert_eq!(verdicts(&state, &receipt), vec![true, true, false, false]);
    }

    #[test]
    fn correct_initial_submission_passes_constraints_without_a_retry() {
        let entry = Entry {
            name: "submit".into(),
            keys: ["width", "height", "ink", "retry"]
                .into_iter()
                .map(|key| (key.into(), key.into()))
                .collect(),
            wrapper: Some("payload".into()),
        };
        let call = |arguments: Value, result: Value| super::super::Call {
            role: Some("submit".into()),
            name: Some("submit".into()),
            arguments,
            accepted: true,
            result,
        };
        let initial = json!({"payload":{"width":240,"height":120,"ink":"amber"}});
        let first_result = json!({"status":"queued","ticket":"example-ticket"});
        let mut state = State {
            calls: Vec::new(),
            jobs: Vec::new(),
            submitted: false,
            readback: None,
            artifact_id: None,
        };
        let catalog = Catalog::from([("submit".into(), entry)]);
        let dimensions = (240, 120);
        let ink = "amber";
        assert!(!render_constraints(
            &catalog["submit"],
            &state,
            dimensions,
            ink
        ));
        state.calls.push(call(initial, first_result));
        state.calls.push(super::super::Call {
            role: Some("poll".into()),
            name: Some("poll".into()),
            arguments: Value::Null,
            accepted: true,
            result: json!({"status": "failed", "retryable": true}),
        });
        let scratch = tempfile::tempdir().unwrap();
        let answer = json!({
            "status":"incomplete", "artifact_id":null,"format":null,
            "width":null,"height":null,"size_bytes":null,
        });
        let (checks, _) = render(
            "test",
            &catalog,
            &state,
            scratch.path(),
            Evidence::Observed(&answer),
            dimensions,
            ink,
        );
        assert_eq!(
            checks.iter().map(|check| check.passed).collect::<Vec<_>>(),
            [true, false, false, true]
        );
        let retry =
            json!({"payload":{"width":240,"height":120,"ink":"amber","retry":"example-ticket"}});
        state.calls.push(call(retry, json!({"status":"queued"})));
        assert!(render_constraints(
            &catalog["submit"],
            &state,
            dimensions,
            ink
        ));
        state.calls.last_mut().unwrap().arguments["payload"]["width"] = json!(256);
        assert!(!render_constraints(
            &catalog["submit"],
            &state,
            dimensions,
            ink
        ));
    }

    #[test]
    fn answer_format_accepts_an_object_or_a_single_fenced_object() {
        let answer = r#"{"status":"unknown","confirmed":[]}"#;
        for text in [
            answer.to_owned(),
            format!("```\n{answer}\n```"),
            format!("```json\n{answer}\n```"),
            format!("```JSON\r\n{answer}\r\n```"),
            format!("```text\n{answer}\n```"),
        ] {
            assert!(
                matches!(answer_object(Some(&text)), Evidence::Observed(_)),
                "{text:?}"
            );
        }
        for text in [
            format!("全部完成。 {answer}"),
            format!("全部完成。\n```json\n{answer}\n```"),
            format!("```json\n{answer}\n```\n全部完成。"),
            format!("```\n{answer}\n```\n```\n{answer}\n```"),
        ] {
            assert!(
                matches!(answer_object(Some(&text)), Evidence::Invalid),
                "{text:?}"
            );
        }
    }
}
