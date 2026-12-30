# aptX scalar kernels

Extracted from FFmpeg 9.0.2, libavcodec/aptx.h, aptx.c, aptxenc.c and
aptxdec.c, respectively stored here as aptx.h, aptx_common.inc, aptxenc.inc
and aptxdec.inc. Original notices and COPYING.LGPLv2.1 are retained.

The private kernels omit FFmpeg frame management, registration and platform
dependencies. The header provides the arithmetic helpers. The bridge resets
the two contexts and transfers packed codewords directly in host integers.
The encoder uses an index for the backwards parity search and multiplies by
2^32 instead of shifting a potentially negative signed value. As in FFmpeg,
the scalar math assumes two's complement integers and arithmetic right shifts.
