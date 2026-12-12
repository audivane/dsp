#!/usr/bin/env python3
"""Print circuit-fit residuals and optionally update the stock approximations."""

import argparse
import json
import math
from pathlib import Path
import re
import subprocess
import tempfile


CATALOG = Path("crates/protocol/catalog/harmonics_systems.json")
SYSTEM = re.compile(r'^  \{\n    "id": "([^"]+)"', re.MULTILINE)
DEVICE = re.compile(r'^        \{\n          "id": "([^"]+)"', re.MULTILINE)
APPROXIMATION = re.compile(r'^          "approximation": \{', re.MULTILINE)


def circuit_wiring(system):
    config = system["config"]
    return {
        **config,
        "devices": [
            {key: value for key, value in device.items() if key != "approximation"}
            for device in config["devices"]
        ],
    }


def update_catalog(rows, reference=None):
    original = CATALOG.read_text()
    decoded = json.loads(original)
    if reference is not None:
        baseline = {system["id"]: circuit_wiring(system) for system in json.loads(reference.read_text())}
        selected = {row["system"] for row in rows}
        for system in decoded:
            if system["id"] in selected and circuit_wiring(system) != baseline[system["id"]]:
                raise ValueError(f'{system["id"]} uses different wiring in the supplied catalog')
    decoder = json.JSONDecoder()
    systems = {match[1]: match.start() for match in SYSTEM.finditer(original)}
    edits = []
    for row in rows:
        system, device = row["system"], row["device"]
        system_text = original[systems[system]:]
        config = next(item["config"] for item in decoded if item["id"] == system)
        stored = next(item for item in config["devices"] if item["id"] == device)
        match = next(
            item for item in DEVICE.finditer(system_text)
            if item[1] == device
        )
        text = system_text[match.start():]
        parsed, end = decoder.raw_decode(text, 8)
        if parsed != stored:
            raise ValueError(f"could not locate {system}/{device}")
        replacement = json.dumps(row["approximation"], indent=2, ensure_ascii=False)
        replacement = replacement.replace("\n", "\n          ")
        approximation = APPROXIMATION.search(text, 0, end)
        base = systems[system] + match.start()
        if approximation:
            start = approximation.end() - 1
            _, stop = decoder.raw_decode(text, start)
            edits.append((base + start, base + stop, replacement))
        else:
            insert_at = base + end - len("\n        }")
            edits.append((insert_at, insert_at, f',\n          "approximation": {replacement}'))
        stored["approximation"] = row["approximation"]

    updated = original
    for start, stop, replacement in sorted(edits, reverse=True):
        updated = updated[:start] + replacement + updated[stop:]
    if json.loads(updated) != decoded:
        raise ValueError("catalog update altered data outside the fitted models")
    with tempfile.NamedTemporaryFile(mode="w", dir=CATALOG.parent, delete=False) as output:
        path = Path(output.name)
        try:
            output.write(updated)
            output.close()
            path.chmod(CATALOG.stat().st_mode & 0o777)
            path.replace(CATALOG)
        finally:
            path.unlink(missing_ok=True)


def error_distribution(grid, harmonic_floor=-90.0):
    errors = {name: [] for name in ("gain", "magnitude", "phase", "thd")}
    for hz, level, circuit, fit in grid:
        if not circuit["settled"] or not fit["settled"]:
            continue
        errors["gain"].append((abs(circuit["gain_db"] - fit["gain_db"]), hz, level, None))
        if circuit["thd_db"] >= -90.0:
            errors["thd"].append((abs(circuit["thd_db"] - fit["thd_db"]), hz, level, None))
        for order, ((reference, ref_phase), (actual, act_phase)) in enumerate(
                zip(circuit["h2_h5"], fit["h2_h5"]), start=2):
            if reference < 10 ** (harmonic_floor / 20):
                continue
            magnitude = 20 * abs(math.log10(reference / max(actual, 1e-12)))
            phase = abs((act_phase - ref_phase + 180) % 360 - 180) if actual > 1e-8 else 180.0
            errors["magnitude"].append((magnitude, hz, level, order))
            errors["phase"].append((phase, hz, level, order))
    return errors


def distribution_cell(values, show_level):
    if not values:
        return "n/a"
    ordered = sorted(error for error, *_ in values)

    def percentile(fraction):
        position = fraction * (len(ordered) - 1)
        lo = int(position)
        return ordered[lo] + (position - lo) * (ordered[math.ceil(position)] - ordered[lo])

    worst, hz, level, order = max(values, key=lambda point: point[0])
    location = f"{hz:g} Hz"
    if show_level:
        location += f", {level:+g} dBFS"
    if order is not None:
        location += f", H{order}"
    return f"{percentile(0.5):.2f} / {percentile(0.9):.2f} / {worst:.2f} ({location})"


def volume_cells(calibration):
    def outcome(value):
        return "n/a" if value is None else "Yes" if value else "No"

    return [
        outcome(calibration.get("across_volume_clean", False)),
        outcome(calibration.get("across_volume_overdrive")),
    ]


def summarize_volume(rows):
    lines = [
        "| System / device | Clean range | Into overdrive |",
        "| --- | --- | --- |",
    ]
    for row in rows:
        label = f'{row["system"]} / {row["device"]}'
        clean, overdrive = volume_cells(row["approximation"]["circuit_fit"])
        lines.append(f"| {label} | {clean} | {overdrive} |")
    return "\n".join(lines) + "\n"


def summarize(rows, rate):
    def number(value, places=1):
        return "n/a" if value is None else f"{value:.{places}f}"

    def dbc(value):
        return 20 * math.log10(max(value, 1e-8))

    lines = [
        "# Catalog circuit fit residuals",
        "",
        f"Both paths ran at {rate:g} Hz. The circuit uses the stored solver tier.",
        "Each device was driven in isolation at its input-jack voltage reference into its graph termination.",
        "The grid runs from 20 Hz to 10 kHz. The midband includes the wired playback drive span.",
        "The 1 kHz scan looks for 0.5 dB of fundamental compression through at least +12 dBFS or the graph's reach plus 4 dB.",
        "Tones fade in over 35 ms. Consecutive coherent windows are compared before recording phasors, with at least 1 s of settling at 20 and 40 Hz.",
        "The separately measured idle supply waveform is subtracted at the matching phase before extracting driven harmonics.",
        "The response column is the absolute loaded gain error at -40 dBFS.",
        "H2 to H5 compare -12, -6, -3 and 0 dBFS above a circuit floor of -90 dBc.",
        "THD uses H2 through H9. The trend is the largest error in a change of THD between adjacent measured levels.",
        "Output recovery is the 63% return from the gain excursion in the second 20 ms window after the burst.",
        "Rail timing is the 63% attack and release of the 1 kHz step, in circuit / fit order.",
        "A value of n/a means the excursion was below threshold or no crossing was observed in 400 ms.",
        "",
        "| System / device | Top dBFS | Gain dB | H2-H5 dB | H2-H5 ° | THD dB | Trend dB | Recovery ms (circuit / fit) | Rail attack ms | Rail release ms |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for row in rows:
        r = row["residuals"]
        c = row["circuit_recovery"]
        f = row["approximation_recovery"]
        label = f'{row["system"]} / {row["device"]}'
        columns = [number(row["overdrive_db"], 0), number(r["response_db"], 2)]
        columns.extend(number(r[key]) for key in ("h2_h5_db", "h2_h5_deg", "thd_db", "thd_trend_db"))
        columns.extend([
            f'{number(c["output_recovery_ms"])} / {number(f["output_recovery_ms"])}',
            f'{number(c["rail_attack_ms"])} / {number(f["rail_attack_ms"])}',
            f'{number(c["rail_recovery_ms"])} / {number(f["rail_recovery_ms"])}',
        ])
        lines.append(f"| {label} | " + " | ".join(columns) + " |")
    if all("accuracy" in row["approximation"]["circuit_fit"] for row in rows):
        lines.extend([
            "", "## Reference-level accuracy", "",
            "Worst settled H2 to H5 errors at 1 kHz and -6 or 0 dBFS, with a circuit harmonic floor of -60 dBc.",
            "",
            "| System / device | Magnitude dB | Phase ° | Both levels settled | Clean range | Into overdrive |",
            "| --- | ---: | ---: | --- | --- | --- |",
        ])
        for row in rows:
            calibration = row["approximation"]["circuit_fit"]
            accuracy = calibration["accuracy"]
            label = f'{row["system"]} / {row["device"]}'
            clean, overdrive = volume_cells(calibration)
            lines.append(f'| {label} | {number(accuracy.get("magnitude_db"), 2)} | '
                         f'{number(accuracy.get("phase_deg"))} | {"Yes" if accuracy["settled"] else "No"} | '
                         f'{clean} | {overdrive} |')

    lines.extend([
        "", "## Midband harmonics", "",
        "Settled 1 kHz measurements in dBc, circuit / approximation. The levels are relative to the fitted device's nominal input voltage.",
        "Values at and below the -160 dBc measurement floor are shown as -160. An asterisk marks an unsettled point.",
        "",
        "| System / device | Input dBFS | H2 | H3 | H4 | H5 |",
        "| --- | ---: | ---: | ---: | ---: | ---: |",
    ])
    for row in rows:
        for hz, level, circuit, fit in row["grid"]:
            if hz != 1000 or level not in (-20, -6, 0):
                continue
            label = f'{row["system"]} / {row["device"]}'
            if not (circuit["settled"] and fit["settled"]):
                label += " *"
            columns = []
            for (reference, _), (actual, _) in zip(circuit["h2_h5"], fit["h2_h5"]):
                columns.append(f"{dbc(reference):.1f} / {dbc(actual):.1f}")
            lines.append(f"| {label} | {level:+.0f} | " + " | ".join(columns) + " |")

    lines.extend([
        "", "## Error distributions", "",
        "Every cell lists median / 90th percentile / worst absolute error and the location of the worst point. The device row covers all frequencies and levels for gain and THD, and -12 to 0 dBFS for H2 to H5. Each level row uses its full frequency grid.",
        "Rows that reach the settling cap with drifting phasors are excluded and listed below. Reference harmonics below -90 dBc and THD below -90 dB are excluded. The last two columns show the subset at or above -60 dBc.",
        "",
        "| System / device | dBFS | Gain dB | H2-H5 dB | H2-H5 ° | THD dB | H2-H5 dB ≥ -60 dBc | H2-H5 ° ≥ -60 dBc |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ])
    for row in rows:
        grid = row["grid"]
        for level in [None, *sorted({point[1] for point in grid})]:
            subset = grid if level is None else [point for point in grid if point[1] == level]
            errors = error_distribution(subset)
            signed_grid = [point for point in grid if -12 <= point[1] <= 0] if level is None else subset
            signed_errors = error_distribution(signed_grid) if level is None else errors
            strongest = error_distribution(signed_grid, -60.0)
            columns = [errors["gain"], signed_errors["magnitude"], signed_errors["phase"],
                       errors["thd"], strongest["magnitude"], strongest["phase"]]
            label = f'{row["system"]} / {row["device"]}' if level is None else ""
            lines.append(f"| {label} | {number(level, 0) if level is not None else 'All'} | "
                         + " | ".join(distribution_cell(values, level is None) for values in columns) + " |")

    unsettled = [
        (row, [(hz, level, "both" if not circuit["settled"] and not fit["settled"]
                else "circuit" if not circuit["settled"] else "fit")
               for hz, level, circuit, fit in row["grid"]
               if not circuit["settled"] or not fit["settled"]])
        for row in rows
    ]
    if any(points for _, points in unsettled):
        lines.extend(["", "## Rows without steady phasors", ""])
        for row, points in unsettled:
            if points:
                label = f'{row["system"]} / {row["device"]}'
                lines.append(f"- **{label}**. " + ", ".join(
                    f"{hz:g} Hz at {level:+g} dBFS ({side})" for hz, level, side in points))

    before = [row for row in rows if row["previous"]]
    if before:
        lines.extend(["", "## Existing approximations", ""])
        for row in before:
            r = row["previous"]
            lines.append(
                f'- **{row["system"]} / {row["device"]}**. The previous fit measured '
                f'{r["response_db"]:.2f} dB loaded gain error, {r["h2_h5_db"]:.1f} dB '
                f'and {r["h2_h5_deg"]:.0f}° signed harmonic error, and '
                f'{r["thd_db"]:.1f} dB THD error.'
            )
    lines.extend(["", "## Fit limitations"])
    for row in rows:
        lines.extend(["", f'### {row["system"]} / {row["device"]}', ""])
        calibration = row["approximation"]["circuit_fit"]
        if note := calibration.get("core_note"):
            lines.append(note)
            lines.append("")
        lines.extend([f"- {note}" for note in calibration["limitations"]] or ["All measured targets matched."])
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="target/debug/examples/harmonics_circuit_fit")
    parser.add_argument("--apply", action="store_true")
    parser.add_argument("--verify-volume", action="store_true", help="refresh the volume claims on existing fits")
    parser.add_argument("--catalog", type=Path, help="read an older catalog to compare its approximations")
    parser.add_argument("--report", type=Path)
    parser.add_argument("--measurements", type=Path)
    parser.add_argument("systems", nargs="*")
    args = parser.parse_args()
    command = [str(Path(args.binary).resolve())]
    if args.verify_volume:
        command.append("--verify-volume")
    if args.catalog:
        command.extend(["--catalog", str(args.catalog)])
    raw = subprocess.check_output([*command, *args.systems], text=True)
    data = json.loads(raw)
    if args.apply:
        update_catalog(data["devices"], args.catalog)
    summary = (summarize_volume(data["devices"]) if args.verify_volume
               else summarize(data["devices"], data["rate_hz"]))
    if args.report:
        args.report.write_text(summary)
    else:
        print(summary, end="")
    if args.measurements:
        args.measurements.write_text(raw)


if __name__ == "__main__":
    main()
