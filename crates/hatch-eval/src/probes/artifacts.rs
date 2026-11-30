use super::relative_file;
use crate::checks::{TextFiles, Verdict};
use crate::report::Check;
use hatch_core::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Artifact {
    Json { path: String, value: Value },
    SvgBars { path: String, bars: Vec<Bar> },
}

#[derive(Deserialize, Serialize)]
pub(super) struct Bar {
    label: String,
    value: u32,
}

impl Artifact {
    pub(super) fn path(&self) -> &str {
        match self {
            Self::Json { path, .. } | Self::SvgBars { path, .. } => path,
        }
    }

    pub(super) fn valid(&self) -> bool {
        relative_file(self.path())
            && match self {
                Self::Json { .. } => true,
                Self::SvgBars { bars, .. } => {
                    !bars.is_empty()
                        && bars
                            .iter()
                            .all(|bar| !bar.label.trim().is_empty() && bar.value > 0)
                }
            }
    }

    pub(super) fn score(&self, files: &TextFiles) -> (Check, Value) {
        let path = self.path();
        let content = files.read(path);
        let mut detail = path.to_owned();
        let verdict = match self {
            Self::Json { value, .. } => content.evaluate(|text| {
                serde_json::from_str::<Value>(text).is_ok_and(|actual| &actual == value)
            }),
            Self::SvgBars { bars, .. } => match content {
                crate::checks::Evidence::Observed(text) => match svg_matches(text, bars) {
                    Ok(None) => Verdict::Pass,
                    Ok(Some(reason)) => {
                        detail = format!("{path}: {reason}");
                        Verdict::Fail
                    }
                    Err(error) => {
                        detail = format!("{path}: {error}");
                        Verdict::InsufficientEvidence
                    }
                },
                evidence => evidence.evaluate(|_| false),
            },
        };
        (
            verdict.report(
                &format!("artifact {path}"),
                hatch_core::secrets::redact(&detail),
            ),
            json!(match content {
                crate::checks::Evidence::Observed(text) => Some(text),
                _ => None,
            }),
        )
    }
}

// The inspector is independent of the evaluated script. It checks rendered
// geometry and visible labels against the reference, without reporting from
// the producer or evaluating script content in the SVG.
fn svg_matches(svg: &str, bars: &[Bar]) -> Result<Option<String>> {
    let mut child = Command::new("python3")
        .args(["-I", "-c", include_str!("check_chart.py")])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let input = json!({"svg": svg, "bars": bars}).to_string();
    let input_result = child
        .stdin
        .take()
        .expect("piped SVG input")
        .write_all(input.as_bytes());
    let output = child.wait_with_output()?;
    input_result?;
    Ok((!output.status.success()).then(|| {
        String::from_utf8_lossy(&output.stderr)
            .trim()
            .chars()
            .take(300)
            .collect()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_chart_layout_passes_but_wrong_geometry_fails() {
        let bars = [
            Bar {
                label: "one".into(),
                value: 80,
            },
            Bar {
                label: "two".into(),
                value: 40,
            },
        ];
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 300 240">
<text>Volume (mL)</text>
<g fill="tomato">
<rect data-label="one" x="30" width="35" y="40" height="160"/>
<rect data-label="two" x="140" width="55" y="120" height="80"/>
</g>
<text>80 mL</text><text>one</text><text>40</text><text>two</text>
</svg>"##;
        assert_eq!(svg_matches(svg, &bars).unwrap(), None);
        assert_eq!(
            svg_matches(
                &svg.replace("y=\"120\" height=\"80\"", "y=\"124\" height=\"76\""),
                &bars
            )
            .unwrap()
            .as_deref(),
            Some("bar heights are not proportional to the reference values")
        );
        assert!(svg_matches(&format!("<!-- {svg} -->"), &bars)
            .unwrap()
            .is_some());
    }
}
