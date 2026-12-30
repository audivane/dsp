#pragma once

#include <stdint.h>
#include "utility.h"

typedef struct {
    const uint8_t *Buffer;
    int Position;
    int Bytes;
} BitReaderCxt;

static inline void InitBitReaderCxt(BitReaderCxt *br, const uint8_t *buffer, int bytes)
{
    br->Buffer = buffer;
    br->Position = 0;
    br->Bytes = bytes;
}

// LDAC fields are at most 16 bits. Zero-extend truncated Huffman lookahead,
// then reject actual consumption beyond the packet in ldacDecode.
static inline uint32_t PeekInt(const BitReaderCxt *br, int bits)
{
    const int i = br->Position / 8;
    const int shift = br->Position % 8;
    uint32_t value = 0;
    if (i < br->Bytes) value |= (uint32_t)br->Buffer[i] << 16;
    if (i + 1 < br->Bytes) value |= (uint32_t)br->Buffer[i + 1] << 8;
    if (i + 2 < br->Bytes) value |= br->Buffer[i + 2];
    return (value >> (24 - shift - bits)) & ((1u << bits) - 1);
}

static inline uint32_t ReadInt(BitReaderCxt *br, int bits)
{
    uint32_t value = PeekInt(br, bits);
    br->Position += bits;
    return value;
}

static inline int32_t ReadSignedInt(BitReaderCxt *br, int bits)
{
    return SignExtend32(ReadInt(br, bits), bits);
}

static inline void AlignPosition(BitReaderCxt *br, int multiple)
{
    br->Position = (br->Position + multiple - 1) / multiple * multiple;
}
