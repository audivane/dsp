#!/usr/bin/env python3
"""Write measured input high-pass corners into the stock catalog.

Measure first:
  cargo test -p audivane-dsp-core --test harmonics -- --ignored --exact stock_input_high_pass::measure
then run this from the repository root. Only `input_high_pass` changes; every
other field of each approximation stays as it is.
"""

import json
from pathlib import Path

MEASURED = Path("target/stock_input_high_pass.json")
CATALOG = Path("crates/protocol/catalog/harmonics_systems.json")


def main():
    measured = json.loads(MEASURED.read_text())
    systems = json.loads(CATALOG.read_text())
    by_id = {system["id"]: system for system in systems}
    for row in measured:
        devices = by_id[row["system"]]["config"]["devices"]
        device = next(d for d in devices if d["id"] == row["device"])
        fit = device["approximation"]
        items = [(k, v) for k, v in fit.items() if k != "input_high_pass"]
        # Keys stay in alphabetical order.
        at = next((i for i, (k, _) in enumerate(items) if k > "input_high_pass"), len(items))
        items.insert(at, ("input_high_pass", {"corners_hz": row["corners_hz"]}))
        device["approximation"] = dict(items)
        print(f'{row["system"]}.{row["device"]}: {row["corners_hz"]} Hz, '
              f'worst 1 to 20 Hz error {row["error_db"]:.2f} dB')
    CATALOG.write_text(json.dumps(systems, indent=2, ensure_ascii=False) + "\n")


if __name__ == "__main__":
    main()
