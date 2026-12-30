# micro-pair-2048 test fixture

A tiny export of the Round 9 design (b) guitar and piano pair as packaged
(`stems-r9` package-b) for tests of the native engine: one joint trunk of
Round 3 blocks (bass band layout, two layers, 4096-point long features on an
asymmetric window) on a 2048-point asymmetric carrier, two complex head sets
(guitar, piano) with the smooth bound `m / sqrt(1 + |m|^2 / 4)`, and the base
context: the drums, bass and vocals global GRU states (`[2, 1, 8]` each, the
micro-R3 specialists' width) whose last layers go through a projection added
to every band. Exported by the pair's own exporter (`r9b_export.export`),
with band width 4, global width 8 and seeded weights. No trained weights.

- Code: the Round 9 design code (`r9b_model.py`, `r9b_export.py`, Dec 14)
  and StemgenRT-5.8 (`sweetspotsoundsystem/StemgenRT-5.8`, MIT, commit
  `d4f9f2674d5263aa43dc7dc3f3625dd99acb4171`).
- Script: `make_micro_pair_2048.py`, seed `20261214`, with torch 2.8.0, onnx
  1.23.2 and onnxruntime 1.26.0. Two runs give identical bytes.
- `pair.onnx.gz` is the graph, gzipped (sha256 of the graph
  `b8cca4e35f0f0b5e88d66e6b33c02073712b09ac48dad20d0825b732107624a4`).
  Tests package it with the micro-R3 specialists (`tests/common/mod.rs`,
  `micro_n_merge`).

Regenerate:

```
python make_micro_pair_2048.py <out>/pair.onnx
gzip -9 -n <out>/pair.onnx
```
