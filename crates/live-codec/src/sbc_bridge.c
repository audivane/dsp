#include <stddef.h>
#include "sbc.h"

size_t audivane_sbc_size(void)
{
    return sizeof(struct sbc_state);
}

int audivane_sbc_init(struct sbc_state *s, int kbps, int frames)
{
    if (frames != SBC_FRAMES || kbps < 96 || kbps > 320)
        return -1;
    memset(s, 0, sizeof(*s));
    /* FFmpeg's default stereo mode and nearest whole bitpool. The header
     * takes 32 bits, scale factors 64, and the joint mask another 8. */
    s->joint_stereo = kbps < 180;
    s->bitpool = (kbps * SBC_FRAMES / 48 - 96 - 8 * s->joint_stereo + 8) / 16;
    for (int ch = 0; ch < 2; ++ch)
        for (int i = 0; i < 16; ++i)
            s->offset[ch][i] = 10 * (i + 1);
    return 0;
}

void audivane_sbc_round_trip(struct sbc_state *s, int16_t *left, int16_t *right)
{
    sbc_analyze_channel(s, 0, left);
    sbc_analyze_channel(s, 1, right);
    sbc_quantize_decode(s);
    sbc_synthesize_channel(s, 0, left);
    sbc_synthesize_channel(s, 1, right);
}
