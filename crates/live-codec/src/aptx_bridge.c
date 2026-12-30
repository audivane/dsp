// Compile the private scalar kernels together so only the bridge has linkage.
#include <stddef.h>
#include <string.h>
#include "aptx.h"
#include "aptx_common.inc"
#include "aptxenc.inc"
#include "aptxdec.inc"

typedef struct {
    AptXContext encoder;
    AptXContext decoder;
} AptxState;

size_t audivane_aptx_size(void)
{
    return sizeof(AptxState);
}

static void init_context(AptXContext *ctx, int hd)
{
    ctx->hd = hd;
    for (int ch = 0; ch < NB_CHANNELS; ++ch) {
        for (int band = 0; band < NB_SUBBANDS; ++band) {
            Prediction *prediction = &ctx->channels[ch].prediction[band];
            prediction->prev_sign[0] = prediction->prev_sign[1] = 1;
        }
    }
}

void audivane_aptx_init(void *memory, int hd)
{
    AptxState *state = memory;
    memset(state, 0, sizeof(*state));
    init_context(&state->encoder, hd != 0);
    init_context(&state->decoder, hd != 0);
}

// Two packed 16- or 24-bit codewords per four stereo frames. The decoder
// reconstructs the subbands and checks sync using its own history.
int audivane_aptx_round_trip(void *memory, int32_t pcm[NB_CHANNELS][4])
{
    AptxState *state = memory;
    uint32_t words[NB_CHANNELS];
    aptx_encode_samples(&state->encoder, pcm, words);
    return aptx_decode_samples(&state->decoder, words, pcm);
}
