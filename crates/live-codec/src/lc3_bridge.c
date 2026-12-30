#include <lc3.h>
#include <stddef.h>

enum { FRAME_US = 10000, RATE_HZ = 48000, CHANNELS = 2 };

struct stereo {
    lc3_encoder_mem_48k_t enc[CHANNELS];
    lc3_decoder_mem_48k_t dec[CHANNELS];
    int bytes;
};

size_t audivane_lc3_size(void) {
    return sizeof(struct stereo);
}

int audivane_lc3_init(struct stereo *state, int bps, int frames) {
    if (lc3_frame_samples(FRAME_US, RATE_HZ) != frames)
        return -1;

    state->bytes = lc3_frame_bytes(FRAME_US, bps / CHANNELS);
    if (state->bytes < LC3_MIN_FRAME_BYTES || state->bytes > LC3_MAX_FRAME_BYTES ||
        lc3_resolve_bitrate(FRAME_US, state->bytes) * CHANNELS != bps)
        return -1;

    for (int ch = 0; ch < CHANNELS; ++ch) {
        if (!lc3_setup_encoder(FRAME_US, RATE_HZ, 0, &state->enc[ch]) ||
            !lc3_setup_decoder(FRAME_US, RATE_HZ, 0, &state->dec[ch]))
            return -1;
    }
    return lc3_delay_samples(FRAME_US, RATE_HZ);
}

int audivane_lc3_round_trip(struct stereo *state, float *left, float *right) {
    unsigned char packet[LC3_MAX_FRAME_BYTES];
    float *pcm[CHANNELS] = {left, right};
    for (int ch = 0; ch < CHANNELS; ++ch) {
        /* liblc3 handles are the original storage addresses. */
        if (lc3_encode((lc3_encoder_t)&state->enc[ch], LC3_PCM_FORMAT_FLOAT,
                       pcm[ch], 1, state->bytes, packet) != 0 ||
            lc3_decode((lc3_decoder_t)&state->dec[ch], packet, state->bytes,
                       LC3_PCM_FORMAT_FLOAT, pcm[ch], 1) != 0)
            return -1;
    }
    return 0;
}
