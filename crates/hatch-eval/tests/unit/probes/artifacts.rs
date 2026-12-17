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
