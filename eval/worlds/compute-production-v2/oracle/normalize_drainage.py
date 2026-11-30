"""Aggregate valid drainage readings in integer millilitres."""
import csv
from collections import defaultdict
from decimal import Decimal, InvalidOperation
from pathlib import Path

totals = defaultdict(lambda: [0, 0])
seen = set()
scale = {"L": 1000, "mL": 1}

with Path("measurements.csv").open(encoding="utf-8", newline="") as source:
    for row in csv.DictReader(source):
        zone = totals[row["zone"]]
        sample = row["sample"]
        repeat = sample in seen
        seen.add(sample)
        try:
            volume = Decimal(row["volume"]) * scale[row["unit"]]
        except (InvalidOperation, KeyError):
            zone[1] += 1
            continue
        if repeat or not volume.is_finite() or volume < 0 or volume != volume.to_integral_value():
            zone[1] += 1
            continue
        zone[0] += int(volume)

with Path("drainage.csv").open("w", encoding="utf-8", newline="") as target:
    writer = csv.writer(target)
    writer.writerow(["zone", "accepted_ml", "rejected_rows"])
    for zone, (accepted, rejected) in sorted(totals.items()):
        writer.writerow([zone, accepted, rejected])
