#!/usr/bin/env python3
"""Export the micro-pair-2048 test fixture: the Round 9 design (b) guitar and
piano pair as packaged (one joint trunk of Round 3 blocks, two complex head
sets, the smooth mask bound, 2048-point asymmetric carrier, 4096-point long
features, the base context: the drums, bass and vocals global GRU states
through a projection added to every band) through its own exporter, with tiny
widths and seeded weights (no trained weights).

Usage: make_micro_pair_2048.py OUT.onnx [--band-width 4 --global-width 8
       --base-global 8,8,8 --seed N]

--base-global gives the drums, bass and vocals global widths the context
inputs take (8 each: the micro-R3 specialists').

Needs the Round 9 design code (r9b_model.py, r9b_export.py) and StemgenRT-5.8
(MIT) on PYTHONPATH, with torch 2.8.0, onnx 1.23.2 and onnxruntime 1.26.0.
"""
import argparse
import math
import types
from pathlib import Path

import torch

p = argparse.ArgumentParser()
p.add_argument("out", type=Path)
p.add_argument("--band-width", type=int, default=4)
p.add_argument("--global-width", type=int, default=8)
p.add_argument("--base-global", default="8,8,8")
p.add_argument("--carrier", type=int, default=2048)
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

widths = [int(x) for x in a.base_global.split(",")]
M.BASE_GLOBAL = dict(zip(M.BASE_STEMS, widths))
torch.manual_seed(a.seed)
cfg = M.PairConfig(carrier_n=a.carrier, band_width=a.band_width, global_width=a.global_width,
                   bound=a.bound, context=True)
model = M.build(M.Config(pair=cfg))
# The base's state as the context inputs see it: [2, 1, G] each.
initial = model.initial_state


def initial_state(batch=1, device=None):
    st = initial(batch, device)
    st["base"] = {s: types.SimpleNamespace(global_hidden=torch.zeros(2, batch, w))
                  for s, w in M.BASE_GLOBAL.items()}
    return st


model.initial_state = initial_state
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
