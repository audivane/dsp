# micro-R3 test fixture

A tiny export of the bundled stems architecture for tests of the native
engine: the real StemgenRT model code (drums specialist with its waveform
branch, bass specialist with its 4096-point path, vocals band model, the
residual merge), with band width 4, global width 8, waveform basis 8 and
seeded random weights. No trained weights.

- Upstream code: `sweetspotsoundsystem/StemgenRT-5.8` (MIT) at commit
  `d4f9f2674d5263aa43dc7dc3f3625dd99acb4171`.
- Script: `make_micro_r3.py`, seed `20261213`, with torch 2.8.0, onnx 1.23.2
  and onnxruntime 1.26.0 (the versions the bundle was exported with, so the
  graph structure is the bundle's).
- `split/*.onnx.gz` are the graphs, gzipped; `SHA256SUMS` lists the
  uncompressed files. Tests unpack them into a temporary package folder.

Regenerate:

```
python make_micro_r3.py <StemgenRT-5.8 checkout> <out>
gzip -9 -n <out>/split/*.onnx
```
