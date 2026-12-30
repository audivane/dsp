# LDAC at 48 kHz

The scalar C sources come from the same revisions as the ABX browser materials.

- [AOSP libldac](https://android.googlesource.com/platform/external/libldac/+/eeee1a3f5f8df1282e3a6d297085885fd886737b) supplies the floating-point encoder in `enc/`.
- [hegdi/libldacdec](https://github.com/hegdi/libldacdec/tree/7f3bd6cc1586b764b02f2e4f20b16c7ff18758b9) supplies the decoder in `dec/`.

Only the stereo encoder and decoder are built. The bridge supplies the encoder
block, channel and transform storage in place. It initializes shared MDCT and
Huffman tables once, outside the per-stream reset path. The encoder packs
signed fields through unsigned shifts and reserves two trailing bytes for
its three-byte stores.

Local decoder changes bound bit reads and table indices, validate 48 kHz
stereo frame sizes, avoid undefined shifts, and remove debug output, assertions
and unused tools. The gradient direction, residual precision index and zero
scale factor follow the encoder's quantization tables. The decoder uses C11
in place of GNU statement expressions.
