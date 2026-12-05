#!/usr/bin/env python3
"""Summarize the paced Class AB work-cap measurement (docs/classab-research.md).

Standard library only. OUTPUT is one `<pacing>-<priority>` folder that
`classab-measure --matrix table6` wrote (`--smoke` for its smoke matrix);
the tables go to OUTPUT/summary.
"""

import argparse
from collections import defaultdict
import csv
from fractions import Fraction
import math
from pathlib import Path
from statistics import median

FORMATS = ((48000, 128), (44100, 1024))
STIMULI = ("trip", "clip0", "relapse", "program-bursts", "program")
ARMS = ("adaptive", "fixed_extended", "fixed_reduced")
KEY = ("rate", "frames", "stimulus", "arm")
RUN = (*KEY, "repeat")
PHASE = (*KEY, "phase")
H4 = (*PHASE, "mode", "channel")
SWITCH = (*PHASE, "from_mode", "to_mode", "occurrence", "channel")
TIMING = (
    "callbacks", "service_overruns", "schedule_misses", "service_overrun_share",
    "schedule_miss_share", "p50_periods", "p99_periods", "max_periods",
    "extended_s", "reduced_s", "worker_late", "cap_denials", "failed_or_skipped",
    "unacknowledged_blocks", "other_unapplied_steps", "downs", "returns",
    "first_down_s", "first_return_s", "first_return_calm_polls", "timeout",
)
H4_METRICS = ("windows", "h4_dbc", "worker_late_blocks")
SWITCH_METRICS = (
    "time_s", "polls_since_switch", "return_calm_polls", "acknowledged", "step_fs",
    "local_max_step_fs", "step_ratio", "full_window", "same_phase", "worker_late_blocks",
)
PAIRED = (
    "p50_periods", "p99_periods", "max_periods", "service_overrun_share",
    "schedule_miss_share", "worker_late", "cap_denials", "failed_or_skipped",
)


def read(path):
    with path.open(newline="") as stream:
        return list(csv.DictReader(stream))


def write(path, fields, rows):
    with path.open("w", newline="") as stream:
        output = csv.DictWriter(stream, fields)
        output.writeheader()
        output.writerows(rows)


def buckets(rows, keys):
    groups = defaultdict(list)
    for row in rows:
        groups[tuple(row[key] for key in keys)].append(row)
    return groups


def aggregate(rows, keys, metrics):
    for key, runs in sorted(buckets(rows, keys).items()):
        row = dict(zip(keys, key), n_rows=len(runs))
        for metric in metrics:
            values = [r[metric] for r in runs if r[metric] is not None]
            row[f"{metric}_n"] = len(values)
            if values:
                row.update({
                    f"{metric}_median": median(values),
                    f"{metric}_min": min(values),
                    f"{metric}_max": max(values),
                })
        yield row


def pooled_fields(keys, metrics):
    return (*keys, "n_rows", *(f"{field}_{stat}" for field in metrics
                              for stat in ("n", "median", "min", "max")))


def timing(rows, switches, period, status):
    service_ns = sorted(int(row["service_ns"]) for row in rows)
    n = len(service_ns)
    overruns = sum(ns * period.denominator >= period.numerator for ns in service_ns)
    misses = sum(int(row["lateness_ns"]) > 0 for row in rows)
    extended = sum(row["mode"] == "extended" for row in rows)
    ns = float(period)
    # Use one channel to count events. Both channels share the switch time.
    downs = [row for row in switches if row["to_mode"] == "reduced"]
    returns = [row for row in switches if row["to_mode"] == "extended"]
    start = float(rows[0]["time_s"])
    return dict(
        status=status, callbacks=n, service_overruns=overruns, schedule_misses=misses,
        service_overrun_share=overruns / n, schedule_miss_share=misses / n,
        p50_periods=median(service_ns) / ns,
        p99_periods=service_ns[math.ceil(0.99 * n) - 1] / ns, max_periods=service_ns[-1] / ns,
        extended_s=extended * ns / 1e9, reduced_s=(n - extended) * ns / 1e9,
        worker_late=sum(int(row["worker_late"]) for row in rows),
        cap_denials=sum(int(row["cap_denials"]) for row in rows),
        failed_or_skipped=sum(int(row["failed_or_skipped"]) for row in rows),
        unacknowledged_blocks=sum(row["acknowledged"] == "0" for row in rows),
        other_unapplied_steps=sum(row["poll_step"] == "other_unapplied" for row in rows),
        downs=len(downs), returns=len(returns),
        first_down_s=round(downs[0]["time_s"] - start, 9) if downs else None,
        first_return_s=round(returns[0]["time_s"] - start, 9) if returns else None,
        first_return_calm_polls=returns[0]["return_calm_polls"] if returns else None,
        timeout=int(status == "timeout"),
    )


def summarize_run(root, meta):
    path = root / "_".join(str(meta[k]) for k in RUN)
    callbacks = read(path / "callbacks.csv")
    phases = read(path / "phases.csv")
    switches = read(path / "switches.csv")
    h4 = read(path / "h4.csv")
    if (not callbacks or sum(int(phase["blocks"]) for phase in phases) != len(callbacks)
            or any(int(row["block"]) != i or
                   any(str(meta[key]) != row[key] for key in RUN)
                   for i, row in enumerate(callbacks))):
        raise ValueError(f"Invalid callback coverage in {path}")
    period = Fraction(10**9 * meta["frames"], meta["rate"])
    status = {phase["phase"]: phase["status"] for phase in phases}
    overall = "timeout" if "timeout" in status.values() else phases[-1]["status"]

    occurrence = defaultdict(int)
    for row in switches:
        row.update(meta)
        row["block"] = int(row["block"])
        row["channel"] = int(row["channel"])
        counter = tuple(row[key] for key in SWITCH if key != "occurrence")
        occurrence[counter] += 1
        row["occurrence"] = occurrence[counter]
        for field in SWITCH_METRICS:
            row[field] = float(row[field]) if row[field] else None

    single_channel = [row for row in switches if row["channel"] == 0]
    phase_rows = []
    for (phase,), rows in buckets(callbacks, ("phase",)).items():
        events = [event for event in single_channel if event["phase"] == phase]
        phase_rows.append(dict(meta, phase=phase, **timing(
            rows, events, period, status.get(phase, overall),
        )))
    phase_rows.append(dict(meta, phase="all", **timing(callbacks, single_channel, period, overall)))

    for row in h4:
        row.update(meta)
        row["channel"] = int(row["channel"])
        for field in ("start_frame", "window_frames", "worker_late_blocks"):
            row[field] = int(row[field])
        for field in ("h1_fs", "h4_fs", "h4_dbc"):
            row[field] = float(row[field]) if row[field] else None
    h4_runs = []
    for key, windows in buckets(h4, H4).items():
        result = dict(zip(H4, key), repeat=meta["repeat"], windows=len(windows))
        values = [row["h4_dbc"] for row in windows if row["h4_dbc"] is not None]
        result["h4_dbc"] = median(values) if values else None
        result["worker_late_blocks"] = sum(row["worker_late_blocks"] for row in windows)
        h4_runs.append(result)
    return phase_rows, switches, h4, h4_runs


def paired(rows):
    keys = ("rate", "frames", "stimulus", "phase", "repeat")
    for key, runs in sorted(buckets(rows, keys).items()):
        by_arm = {row["arm"]: row for row in runs}
        adaptive = by_arm["adaptive"]
        for arm in ARMS[1:]:
            if arm in by_arm:
                fixed = by_arm[arm]
                if adaptive["callbacks"] != fixed["callbacks"]:
                    raise ValueError(f"Unpaired callback counts for {key}, {arm}")
                yield dict(zip(keys, key), fixed_arm=arm, **{
                    field: adaptive[field] - fixed[field] for field in PAIRED
                })


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="measurement output root")
    parser.add_argument("--smoke", action="store_true", help="expect the short one-repeat smoke matrix")
    args = parser.parse_args()
    timing_rows, switches, h4_windows, h4_runs = [], [], [], []
    for rate, frames in FORMATS:
        for stimulus in STIMULI:
            for arm in ARMS:
                repeats = 1 if args.smoke else (5 if arm == "adaptive" else 3)
                for repeat in range(1, repeats + 1):
                    meta = dict(zip(RUN, (rate, frames, stimulus, arm, repeat)))
                    timing, events, windows, harmonics = summarize_run(args.output, meta)
                    timing_rows.extend(timing)
                    switches.extend(events)
                    h4_windows.extend(windows)
                    h4_runs.extend(harmonics)

    summary = args.output / "summary"
    summary.mkdir(exist_ok=True)
    pair_keys = ("rate", "frames", "stimulus", "phase", "fixed_arm")
    pairs = list(paired(timing_rows))
    for name, keys, metrics, rows, extras in (
        ("timing", PHASE, TIMING, timing_rows, ("status",)),
        ("h4", H4, H4_METRICS, h4_runs, ()),
        ("switches", SWITCH, SWITCH_METRICS, switches, ("block",)),
        ("paired_timing_delta", pair_keys, PAIRED, pairs, ()),
    ):
        write(summary / f"{name}_per_repeat.csv", (*keys, "repeat", *extras, *metrics), rows)
        write(summary / f"{name}_pooled.csv", pooled_fields(keys, metrics),
              aggregate(rows, keys, metrics))
    write(summary / "h4_windows.csv", (
        *H4, "repeat", "start_frame", "window_frames", "h1_fs", "h4_fs", "h4_dbc",
        "worker_late_blocks",
    ), h4_windows)
    print(f"Wrote {len(timing_rows)} timing rows, {len(switches) // 2} switches, "
          f"and {len(h4_windows)} channel windows to {summary}")


if __name__ == "__main__":
    main()
