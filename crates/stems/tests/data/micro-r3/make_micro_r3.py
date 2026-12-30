#!/usr/bin/env python3
"""Export the micro-R3 test fixture: the real StemgenRT code with tiny widths and
seeded random weights (no trained weights), split like the shipped bundle.

Usage: make_micro_r3.py STEMGENRT_DIR OUT_DIR [--seed N]

STEMGENRT_DIR is a checkout of sweetspotsoundsystem/StemgenRT-5.8 (MIT) at the
commit in README.md. Needs torch 2.8.0, onnx 1.23.2 and onnxruntime 1.26.0 (the
versions the R3 package was exported with, so the graph topology matches).
"""
import argparse
import hashlib
import json
import math
import sys
import tempfile
from pathlib import Path

import numpy as np
import onnx
import onnx.utils
import torch

STEMS = ("drums", "bass", "vocals")
AUDIO, OUT = "audio_chunk", "separated_chunk"
# Widths: band (H), global (G), drums waveform basis.
H, G, BASIS = 4, 8, 8


def build(stemgenrt):
    sys.path.insert(0, str(stemgenrt))
    import stemgenrt._model.bands as bands
    real = bands.require

    def lenient(ok, message):
        # The upstream widths start at 16; the fixture is smaller on purpose.
        if message != "Invalid band backbone geometry":
            real(ok, message)

    bands.require = lenient
    from stemgenrt.banded import BandSeparator
    from stemgenrt.specialist import SpecialistSeparator
    from stemgenrt.independent import IndependentStems
    drums = SpecialistSeparator(source="drums", band_width=H, global_width=G, layers=2,
                                feature_n_fft=1024, waveform_basis=BASIS)
    bass = SpecialistSeparator(source="bass", band_width=H, global_width=G, layers=2,
                               feature_n_fft=4096, waveform_basis=0)
    vocals = BandSeparator(sources=("vocals",), band_width=H, global_width=G, layers=2,
                           feature_n_fft=1024)
    for m in (drums, bass, vocals):
        m.eval().requires_grad_(False)
    return IndependentStems(drums=drums, bass=bass, vocals=vocals)


def randomize(model, seed):
    """Uniform weights scaled by fan-in, small biases, norm gains near one. Values
    are multiples of 1/8 before scaling, so the gzipped fixture stays small."""
    g = torch.Generator().manual_seed(seed)
    with torch.no_grad():
        for name, p in sorted(model.named_parameters()):
            u = torch.round((torch.rand(p.shape, generator=g, dtype=torch.float32) * 2 - 1) * 8) / 8
            if name.endswith("norm.weight") or ".norm" in name and p.ndim == 1:
                p.copy_(1 + 0.1 * u)
            elif p.ndim == 1:
                p.copy_(0.1 * u)
            else:
                p.copy_(u / math.sqrt(p.shape[-1] if p.ndim == 2 else p.shape[-2]))


def split(model_path, outdir):
    """Per-stem specialists plus the merge, by graph ancestry (as the bundle's split)."""
    import onnxruntime as ort
    from onnx import helper
    model = onnx.load(str(model_path))
    g = model.graph
    inputs = [i.name for i in g.input]
    states = {s: [n for n in inputs if n.startswith(s + "_")] for s in STEMS}
    owner = {n: s for s, ns in states.items() for n in ns}
    anc = {n: frozenset([n]) for n in inputs}
    for node in g.node:
        a = frozenset()
        for i in node.input:
            if i:
                a |= anc.get(i, frozenset())
        for o in node.output:
            anc[o] = a

    def stems_of(t):
        return {owner[x] for x in anc.get(t, ()) if x in owner}

    frontier = {s: [] for s in STEMS}
    for node in g.node:
        out_stems = set().union(*(stems_of(o) for o in node.output))
        for i in node.input:
            si = stems_of(i)
            if len(si) == 1 and out_stems != si:
                s = next(iter(si))
                if i not in frontier[s]:
                    frontier[s].append(i)
    names = [t for s in STEMS for t in frontier[s]]
    probe = onnx.ModelProto()
    probe.CopyFrom(model)
    for n in names:
        probe.graph.output.append(helper.make_empty_tensor_value_info(n))
    so = ort.SessionOptions()
    so.graph_optimization_level = ort.GraphOptimizationLevel.ORT_DISABLE_ALL
    sess = ort.InferenceSession(probe.SerializeToString(), so, providers=["CPUExecutionProvider"])
    vals = sess.run(names, {i.name: np.zeros(i.shape, np.float32) for i in sess.get_inputs()})
    for n, v in zip(names, vals):
        model.graph.value_info.append(helper.make_tensor_value_info(n, onnx.TensorProto.FLOAT, list(v.shape)))
    for s in STEMS:
        sub = onnx.utils.Extractor(model).extract_model(
            [AUDIO] + states[s], ["next_" + x for x in states[s]] + frontier[s])
        sub.graph.name = s
        onnx.checker.check_model(sub)
        onnx.save(sub, str(outdir / f"{s}.onnx"))
    stop, need, seen, stack = set(names), set(), set(), [OUT]
    prod = {o: n for n in g.node for o in n.output}
    while stack:
        t = stack.pop()
        if t in seen or t in stop:
            continue
        seen.add(t)
        if t in inputs:
            need.add(t)
        elif t in prod:
            stack.extend(x for x in prod[t].input if x)
    merge = onnx.utils.Extractor(model).extract_model([AUDIO] + sorted(need - {AUDIO}) + names, [OUT])
    merge.graph.name = "merge"
    used = {i for n in merge.graph.node for i in n.input}
    keep = [i for i in merge.graph.input if i.name in used]
    del merge.graph.input[:]
    merge.graph.input.extend(keep)
    onnx.checker.check_model(merge)
    onnx.save(merge, str(outdir / "merge.onnx"))
    meta = {"states": states, "frontier": frontier, "merge_inputs": [i.name for i in keep],
            "merge_nodes": len(merge.graph.node)}
    (outdir / "split.json").write_text(json.dumps(meta, indent=1) + "\n")
    return meta


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("stemgenrt", type=Path)
    ap.add_argument("out", type=Path)
    ap.add_argument("--seed", type=int, default=20261213)
    a = ap.parse_args()
    model = build(a.stemgenrt)
    randomize(model, a.seed)
    from stemgenrt import independent_export
    contract = independent_export.interface(model)
    (a.out / "split").mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        onnx_path = Path(tmp) / "independent.onnx"
        report = independent_export.export_fp32(model, onnx_path)
        split(onnx_path, a.out / "split")
    meta = {
        "schema": "audivane-stems-micro-r3-v1",
        "status": "micro-R3 test fixture: StemgenRT code with tiny widths and seeded random weights",
        "released_weights_used": False,
        "upstream": {"repository": "sweetspotsoundsystem/StemgenRT-5.8"},
        "seed": a.seed,
        "interface": {k: contract[k] for k in ("input_names", "output_names", "state_names")},
        "host_contract": {"sample_rate": 44100, "hop_samples": 128,
                          "residual": "other = previous_input_hop - ((drums + bass) + vocals)",
                          "source_order": ["drums", "bass", "vocals", "other"]},
        "export_report": {"architecture": {"graph_alignment_samples": report["graph_alignment_samples"]}},
    }
    (a.out / "independent.json").write_text(json.dumps(meta, indent=1) + "\n")
    files = ["independent.json"] + [f"split/{n}" for n in ("bass.onnx", "drums.onnx", "merge.onnx",
                                                          "split.json", "vocals.onnx")]
    sums = "".join(f"{hashlib.sha256((a.out / f).read_bytes()).hexdigest()}  {f}\n" for f in files)
    (a.out / "SHA256SUMS").write_text(sums)
    total = sum((a.out / f).stat().st_size for f in files)
    print(f"wrote {a.out} ({total} bytes)")


if __name__ == "__main__":
    main()
