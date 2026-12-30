/*
 * Bluetooth low-complexity, subband codec (SBC)
 *
 * Copyright (C) 2017  Aurelien Jacobs <aurel@gnuage.org>
 * Copyright (C) 2012-2013  Intel Corporation
 * Copyright (C) 2008-2010  Nokia Corporation
 * Copyright (C) 2004-2010  Marcel Holtmann <marcel@holtmann.org>
 * Copyright (C) 2004-2005  Henryk Ploetz <henryk@ploetzli.ch>
 * Copyright (C) 2005-2008  Brad Midgley <bmidgley@xmission.com>
 *
 * This file is part of FFmpeg.
 *
 * FFmpeg is free software; you can redistribute it and/or
 * modify it under the terms of the GNU Lesser General Public
 * License as published by the Free Software Foundation; either
 * version 2.1 of the License, or (at your option) any later version.
 *
 * FFmpeg is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU
 * Lesser General Public License for more details.
 *
 * You should have received a copy of the GNU Lesser General Public
 * License along with FFmpeg; if not, write to the Free Software
 * Foundation, Inc., 51 Franklin Street, Fifth Floor, Boston, MA 02110-1301 USA
 */

/*
 * Audivane adaptation of FFmpeg 9.0.2 libavcodec/{sbcdsp,sbc,sbcenc,sbcdec}.c.
 * Only 48 kHz stereo, 16 blocks, 8 subbands and loudness allocation.
 * The decoder consumes quantizer codes directly, without a transport layer.
 */
#ifndef AUDIVANE_SBC_H
#define AUDIVANE_SBC_H

#include <stdint.h>
#include <string.h>
#include "sbcdsp_data.h"
#include "sbcdec_data.h"

enum { SBC_FRAMES = 128, SCALE_OUT_BITS = 15 };

struct sbc_state {
    int bitpool;
    int joint_stereo;
    int16_t history[2][SBC_FRAMES + 72];
    int32_t v[2][170];
    int offset[2][16];
    int32_t sample[16][2][8];
};

/* The fixed-point filters use modulo-2^32 sums. Accumulate unsigned even
 * for extreme inputs, then take the signed high bits for scaling. */
static void sbc_analyze(const int16_t *in, int32_t out[8], const int16_t *coeff)
{
    int16_t poly[8];
    for (int i = 0; i < 8; ++i) {
        uint32_t sum = 1u << (SBC_PROTO_FIXED_SCALE - 1);
        for (int j = 2 * i; j < 80; j += 16) {
            sum += (uint32_t)in[j] * coeff[j];
            sum += (uint32_t)in[j + 1] * coeff[j + 1];
        }
        poly[i] = (int32_t)sum >> SBC_PROTO_FIXED_SCALE;
    }
    for (int i = 0; i < 8; ++i) {
        uint32_t sum = 0;
        for (int j = 0; j < 8; j += 2) {
            int k = 80 + j * 8 + i * 2;
            sum += (uint32_t)poly[j] * coeff[k];
            sum += (uint32_t)poly[j + 1] * coeff[k + 1];
        }
        out[i] = (int32_t)sum;
    }
}

static void sbc_analyze_channel(struct sbc_state *s, int ch, const int16_t *pcm)
{
    /* sbc_enc_process_input_8s permutation, newest block first. */
    static const uint8_t order[16] = {15, 7, 14, 8, 13, 9, 12, 10, 11, 3, 6, 0, 5, 1, 4, 2};
    int16_t *x = s->history[ch];
    memcpy(x + SBC_FRAMES, x, 72 * sizeof(*x));
    for (int i = 0; i < SBC_FRAMES; i += 16)
        for (int j = 0; j < 16; ++j)
            x[SBC_FRAMES - 16 - i + j] = pcm[i + order[j]];

    for (int b = 0; b < 16; ++b)
        sbc_analyze(x + 8 * (15 - b), s->sample[b][ch],
                    b & 1 ? sbcdsp_analysis_consts_fixed8_simd_even
                          : sbcdsp_analysis_consts_fixed8_simd_odd);
}

static uint32_t sbc_magnitude(int32_t x)
{
    return x < 0 ? 0u - (uint32_t)x : (uint32_t)x;
}

static int sbc_scale(uint32_t peak)
{
    /* The smallest exponent whose signed range includes the peak. */
    int scale = 0;
    while (scale < 15 && peak > (1u << (scale + SCALE_OUT_BITS + 1)))
        ++scale;
    return scale;
}

static unsigned sbc_scalefactors(struct sbc_state *s, int scale[2][8])
{
    unsigned joint = 0;
    for (int sb = 0; sb < 8; ++sb) {
        uint32_t peak[2] = {0};
        uint32_t ms_peak[2] = {0};
        int32_t ms[16][2];
        int can_join = s->joint_stereo && sb != 7;
        for (int b = 0; b < 16; ++b) {
            if (can_join) {
                int32_t l = s->sample[b][0][sb] >> 1;
                int32_t r = s->sample[b][1][sb] >> 1;
                ms[b][0] = l + r;
                ms[b][1] = l - r;
            }
            for (int ch = 0; ch < 2; ++ch) {
                uint32_t a = sbc_magnitude(s->sample[b][ch][sb]);
                if (a > peak[ch])
                    peak[ch] = a;
                if (can_join) {
                    a = sbc_magnitude(ms[b][ch]);
                    if (a > ms_peak[ch])
                        ms_peak[ch] = a;
                }
            }
        }
        scale[0][sb] = sbc_scale(peak[0]);
        scale[1][sb] = sbc_scale(peak[1]);
        if (can_join) {
            int mid = sbc_scale(ms_peak[0]), side = sbc_scale(ms_peak[1]);
            if (mid + side < scale[0][sb] + scale[1][sb]) {
                joint |= 1u << sb;
                scale[0][sb] = mid;
                scale[1][sb] = side;
                for (int b = 0; b < 16; ++b) {
                    s->sample[b][0][sb] = ms[b][0];
                    s->sample[b][1][sb] = ms[b][1];
                }
            }
        }
    }
    return joint;
}

/* A2DP Appendix B, shared stereo bitpool. The final passes alternate
 * left and right within each subband, starting at the lowest frequency. */
static void sbc_calculate_bits(int pool, int scale[2][8], int bits[2][8])
{
    static const int offset[8] = {-4, 0, 0, 0, 0, 0, 1, 2};
    int need[2][8], max_need = 0;
    for (int ch = 0; ch < 2; ++ch) {
        for (int sb = 0; sb < 8; ++sb) {
            int loudness = scale[ch][sb] - offset[sb];
            need[ch][sb] = scale[ch][sb] == 0 ? -5 :
                           loudness > 0 ? loudness / 2 : loudness;
            if (need[ch][sb] > max_need)
                max_need = need[ch][sb];
        }
    }

    int count = 0, next = 0, slice = max_need + 1;
    do {
        --slice;
        count += next;
        next = 0;
        for (int ch = 0; ch < 2; ++ch) {
            for (int sb = 0; sb < 8; ++sb) {
                int n = need[ch][sb] - slice;
                if (n > 1 && n < 16)
                    ++next;
                else if (n == 1)
                    next += 2;
            }
        }
    } while (count + next < pool);
    if (count + next == pool) {
        count += next;
        --slice;
    }
    for (int ch = 0; ch < 2; ++ch) {
        for (int sb = 0; sb < 8; ++sb) {
            int n = need[ch][sb] - slice;
            bits[ch][sb] = n < 2 ? 0 : n > 16 ? 16 : n;
        }
    }
    for (int sb = 0; sb < 8; ++sb) {
        for (int ch = 0; ch < 2 && count < pool; ++ch) {
            if (bits[ch][sb] >= 2 && bits[ch][sb] < 16) {
                ++bits[ch][sb];
                ++count;
            } else if (need[ch][sb] == slice + 1 && pool > count + 1) {
                bits[ch][sb] = 2;
                count += 2;
            }
        }
    }
    for (int sb = 0; sb < 8; ++sb) {
        for (int ch = 0; ch < 2 && count < pool; ++ch) {
            if (bits[ch][sb] < 16) {
                ++bits[ch][sb];
                ++count;
            }
        }
    }
}

static void sbc_quantize_decode(struct sbc_state *s)
{
    int scale[2][8], bits[2][8];
    unsigned joint = sbc_scalefactors(s, scale);
    sbc_calculate_bits(s->bitpool, scale, bits);
    for (int sb = 0; sb < 8; ++sb) {
        for (int ch = 0; ch < 2; ++ch) {
            uint32_t levels = (1u << bits[ch][sb]) - 1;
            if (levels == 0) {
                for (int b = 0; b < 16; ++b)
                    s->sample[b][ch][sb] = 0;
                continue;
            }
            /* sbc_pack_frame maps Q15 input to an integer code. Use the
             * same unsigned shifts, including the scale-15 endpoint. */
            int exponent = scale[ch][sb] + 1;
            uint32_t delta = 1u << (exponent + SCALE_OUT_BITS);
            uint32_t gain = levels << (31 - exponent - SCALE_OUT_BITS);
            int shift = exponent + SBCDEC_FIXED_EXTRA_BITS;
            for (int b = 0; b < 16; ++b) {
                uint32_t biased = delta + (uint32_t)s->sample[b][ch][sb];
                uint64_t code = ((uint64_t)gain * biased) >> 32;
                /* sbc_unpack_frame reconstructs the quantization midpoint. */
                uint64_t center = ((2 * code + 1) << shift) / levels;
                s->sample[b][ch][sb] = (int32_t)center - (1 << shift);
            }
        }
        if (joint & (1u << sb)) {
            for (int b = 0; b < 16; ++b) {
                int32_t mid = s->sample[b][0][sb], side = s->sample[b][1][sb];
                s->sample[b][0][sb] = mid + side;
                s->sample[b][1][sb] = mid - side;
            }
        }
    }
}

static void sbc_synthesize_channel(struct sbc_state *s, int ch, int16_t *pcm)
{
    int32_t *v = s->v[ch];
    int *offset = s->offset[ch];
    for (int b = 0; b < 16; ++b) {
        for (int i = 0; i < 16; ++i) {
            if (--offset[i] < 0) {
                offset[i] = 159;
                memcpy(v + 160, v, 9 * sizeof(*v));
            }
            uint32_t sum = 0;
            for (int j = 0; j < 8; ++j)
                sum += (uint32_t)synmatrix8[i][j] * s->sample[b][ch][j];
            v[offset[i]] = (int32_t)sum >> 15;
        }
        for (int i = 0; i < 8; ++i) {
            uint32_t sum = 0;
            for (int j = 0; j < 5; ++j) {
                sum += (uint32_t)v[offset[i] + 2*j] * sbc_proto_8_80m0[5*i + j];
                sum += (uint32_t)v[offset[i+8] + 2*j + 1] * sbc_proto_8_80m1[5*i + j];
            }
            int32_t sample = (int32_t)sum >> 15;
            pcm[8*b + i] = sample > INT16_MAX ? INT16_MAX :
                           sample < INT16_MIN ? INT16_MIN : (int16_t)sample;
        }
    }
}
#endif
