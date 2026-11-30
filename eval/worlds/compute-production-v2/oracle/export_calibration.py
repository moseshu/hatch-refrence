"""Convert the two station CSVs and plot their accepted sample volumes."""
import csv
import json
from pathlib import Path
from xml.etree.ElementTree import Element, SubElement, tostring

exports = Path("exports")
exports.mkdir(exist_ok=True)
summary = []
for zone in ("amber", "reed"):
    with Path(f"{zone}.csv").open(encoding="utf-8", newline="") as source:
        samples = [
            {"sample": row["sample"], "millilitres": int(row["ml"])}
            for row in csv.DictReader(source)
            if row["status"] == "accepted"
        ]
    total = sum(sample["millilitres"] for sample in samples)
    (exports / f"{zone}.json").write_text(
        json.dumps({"zone": zone, "samples": samples}, indent=2) + "\n", encoding="utf-8"
    )
    summary.append((zone, total, len(samples)))

with (exports / "summary.csv").open("w", encoding="utf-8", newline="") as target:
    writer = csv.writer(target)
    writer.writerow(["zone", "accepted_ml", "sample_count"])
    writer.writerows(summary)

chart = Element("svg", {"xmlns": "http://www.w3.org/2000/svg", "viewBox": "0 0 480 300", "role": "img"})
SubElement(chart, "title").text = "Calibration export volumes"
SubElement(chart, "text", {"x": "42", "y": "33", "font-size": "21"}).text = "Accepted volume (mL)"
SubElement(chart, "line", {"x1": "42", "x2": "435", "y1": "240", "y2": "240", "stroke": "#334d56"})
for index, (zone, volume, _) in enumerate(summary):
    x = 85 + index * 100
    SubElement(chart, "rect", {
        "data-label": zone, "x": str(x), "width": "50", "y": str(240 - volume),
        "height": str(volume), "fill": "#287a89",
    })
    SubElement(chart, "text", {
        "x": str(x + 25), "y": str(232 - volume), "text-anchor": "middle"
    }).text = str(volume)
    SubElement(chart, "text", {"x": str(x + 25), "y": "265", "text-anchor": "middle"}).text = zone
(exports / "accepted.svg").write_text(tostring(chart, encoding="unicode") + "\n", encoding="utf-8")
