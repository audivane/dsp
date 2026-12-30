#!/usr/bin/env python3
"""Export the micro-pair test fixture: the Round 9 design (b) guitar and piano
pair graph (one joint trunk of Round 3 blocks, two complex head sets, the
smooth mask bound, 1024-point asymmetric carrier, 4096-point long features)
through its own exporter, with tiny widths and seeded weights (no trained
weights).

Usage: make_micro_pair.py OUT.onnx [--band-width 4 --global-width 8 --seed N]

Needs the Round 9 design code (r9b_model.py, r9b_export.py) and StemgenRT-5.8
(MIT) on PYTHONPATH, with torch 2.8.0, onnx 1.23.2 and onnxruntime 1.26.0.
"""
import argparse
import math
from pathlib import Path

import torch

p = argparse.ArgumentParser()
p.add_argument("out", type=Path)
p.add_argument("--band-width", type=int, default=4)
p.add_argument("--global-width", type=int, default=8)
p.add_argument("--carrier", type=int, default=1024)
p.add_argument("--bound", type=float, default=2.0)
p.add_argument("--seed", type=int, default=20261214)
a = p.parse_args()

# The upstream widths start at 16; the fixture is smaller on purpose.
import stemgenrt._model.bands as bands
real = bands.require


def lenient(ok, message):
    if message != "Invalid band backbone geometry":
        real(ok, message)


bands.require = lenient

import r9b_export as E  # noqa: E402
import r9b_model as M  # noqa: E402

torch.manual_seed(a.seed)
cfg = M.PairConfig(carrier_n=a.carrier, band_width=a.band_width, global_width=a.global_width,
                   bound=a.bound)
model = M.build(M.Config(pair=cfg))
# Uniform weights scaled by fan-in, small biases, norm gains near one; values
# are multiples of 1/8 before scaling, so the gzipped fixture stays small.
g = torch.Generator().manual_seed(a.seed)
with torch.no_grad():
    for name, q in sorted(model.trunks.named_parameters()):
        u = torch.round((torch.rand(q.shape, generator=g) * 2 - 1) * 8) / 8
        if ".norm" in name or name.endswith("norm.weight"):
            q.copy_(1 + 0.1 * u)
        elif q.ndim == 1:
            q.copy_(0.1 * u)
        else:
            q.copy_(u / math.sqrt(q.shape[-1]))
E.export(model.eval(), a.out)
print("exported", a.out)
