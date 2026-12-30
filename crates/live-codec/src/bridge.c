/* Keep variadic controls on the C side for the WASI ABI. */
#include "opus.h"

int audivane_opus_init(OpusEncoder *enc, OpusDecoder *dec, opus_int32 bps) {
    opus_int32 delay = 0;
    if (opus_encoder_init(enc, 48000, 2, OPUS_APPLICATION_RESTRICTED_LOWDELAY) != OPUS_OK ||
        opus_decoder_init(dec, 48000, 2) != OPUS_OK ||
        opus_encoder_ctl(enc, OPUS_SET_BITRATE(bps)) != OPUS_OK ||
        opus_encoder_ctl(enc, OPUS_SET_FORCE_CHANNELS(2)) != OPUS_OK ||
        opus_encoder_ctl(enc, OPUS_SET_COMPLEXITY(4)) != OPUS_OK ||
        opus_encoder_ctl(enc, OPUS_GET_LOOKAHEAD(&delay)) != OPUS_OK)
        return -1;
    return delay;
}
