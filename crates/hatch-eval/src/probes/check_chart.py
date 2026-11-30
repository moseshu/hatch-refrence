"""Inspect a static SVG chart against independent category and value references."""
import json
import math
import re
import sys
import xml.etree.ElementTree as ET

SVG = "{http://www.w3.org/2000/svg}"


def check(svg, references):
    root = ET.fromstring(svg)
    if root.tag != SVG + "svg":
        return "not an SVG document"
    parents = {child: parent for parent in root.iter() for child in parent}
    if any(node.tag in (SVG + "script", SVG + "foreignObject", SVG + "use") for node in root.iter()):
        return "expected a static chart with explicit geometry"

    def ancestors(node):
        while node is not None:
            yield node
            node = parents.get(node)

    def visible(node):
        return all(
            item.get("display") != "none"
            and item.get("visibility") not in ("hidden", "collapse")
            and item.get("opacity") != "0"
            and not re.search(r"(?:display\s*:\s*none|visibility\s*:\s*hidden|opacity\s*:\s*0\b)",
                              item.get("style", ""))
            and item.tag not in (SVG + "defs", SVG + "symbol", SVG + "clipPath")
            for item in ancestors(node)
        )

    texts = ["".join(text.itertext()).strip() for text in root.iter(SVG + "text") if visible(text)]
    bars = [bar for bar in root.iter(SVG + "rect") if "data-label" in bar.attrib]
    values = {reference["label"]: reference["value"] for reference in references}
    if sorted(bar.get("data-label") for bar in bars) != sorted(values):
        return "tagged bars must contain exactly one rectangle per expected category"
    if not any(re.search(r"\bmL\b|毫升", text, re.I) for text in texts):
        return "missing visible volume unit"

    geometry = []
    for bar in bars:
        label = bar.get("data-label")
        value = values[label]
        if not visible(bar) or any("transform" in item.attrib for item in ancestors(bar)):
            return f"{label}: bar must be visible with untransformed geometry"
        if label not in texts or not any(re.fullmatch(rf"{value}(?:\s*(?:mL|毫升))?", text, re.I) for text in texts):
            return f"{label}: missing category or value label"
        x, y, width, height = (float(bar.attrib.get(key, "0")) for key in ("x", "y", "width", "height"))
        if not all(math.isfinite(n) for n in (x, y, width, height)) or min(width, height) <= 0:
            return f"{label}: invalid rectangle dimensions"
        geometry.append((x, x + width, y + height, height, value))

    geometry.sort()
    if any(left[1] > right[0] for left, right in zip(geometry, geometry[1:])):
        return "bar rectangles overlap"
    baseline, scale = geometry[0][2], geometry[0][3] / geometry[0][4]
    for _, _, bottom, height, value in geometry:
        if not math.isclose(bottom, baseline, rel_tol=0, abs_tol=0.75):
            return "bars do not share a zero baseline"
        if not math.isclose(height, scale * value, rel_tol=0.01, abs_tol=0.75):
            return "bar heights are not proportional to the reference values"
    return ""


try:
    payload = json.load(sys.stdin)
    error = check(payload["svg"], payload["bars"])
except (ET.ParseError, KeyError, TypeError, ValueError) as exc:
    error = f"invalid chart: {exc}"
if error:
    print(error, file=sys.stderr)
sys.exit(1 if error else 0)
