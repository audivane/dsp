// One 48 kHz stereo transport frame per call. Bypass the Bluetooth MTU
// packetizer, which otherwise queues several frames at low bitrates.
#include <stdint.h>
#include <string.h>
#include "enc/ldaclib.c"
#include "dec/ldacdec.h"
#include "dec/huffCodes.h"

typedef struct {
    HANDLE_LDAC_STRUCT encoder;
    AC channels[2];
    ACSUB history[2];
    AB block;
    ldacdec_t decoder;
    // pack_store_ldac always touches three bytes, including on the last bit.
    uint8_t packet[LDAC_FRMHDRBYTES + LDAC_MAXSUPNBYTES + 2];
    int16_t decoded[2 * LDAC_1FSLSU];
    int payload;
} StereoLdac;

_Static_assert(_Alignof(StereoLdac) <= 8, "LDAC state alignment");
_Static_assert(sizeof(short) == sizeof(int16_t), "LDAC S16 requires 16-bit short");

size_t audivane_ldac_size(void)
{
    return sizeof(StereoLdac);
}

// Called exactly once from the Rust control-thread constructor.
void audivane_ldac_tables(void)
{
    set_mdct_table_ldac(LDAC_1FSLNN);
    ldacdec_InitHuffmanCodebooks();
    ldacdec_InitMdct();
}

int audivane_ldac_init(StereoLdac *state, int kbps, int frames)
{
    if (frames != LDAC_1FSLSU || (kbps != 330 && kbps != 660 && kbps != 990))
        return -1;

    memset(state, 0, sizeof(*state));
    HANDLE_LDAC enc = &state->encoder;
    // Equivalent to upstream alloc_encode_ldac for one stereo audio block.
    enc->sfinfo.p_ab = &state->block;
    for (int ch = 0; ch < 2; ++ch) {
        enc->sfinfo.ap_ac[ch] = &state->channels[ch];
        state->channels[ch].p_acsub = &state->history[ch];
    }

    // At 375 frames/s, 330/660/990 kbps yield 110/220/330 bytes on the wire.
    const int bytes = kbps / 3;
    state->payload = bytes - LDAC_FRMHDRBYTES;
    int bands, mode, qu_l, qu_h, os_l, os_h, abc;
    if (ldaclib_get_encode_setting(bytes / 2, LDAC_SMPLRATEID_1, &bands, &mode,
                                  &qu_l, &qu_h, &os_l, &os_h, &abc) != LDAC_S_OK ||
        ldaclib_set_config_info(enc, LDAC_SMPLRATEID_1, LDAC_CHCONFIGID_ST,
                                state->payload, 0) != LDAC_S_OK ||
        ldaclib_set_encode_info(enc, bands, mode, qu_l, qu_h, os_l, os_h, abc) != LDAC_S_OK ||
        ldaclib_init_encode(enc) != LDAC_S_OK || enc->nlnn != LDAC_1FSLNN ||
        ldacdecInit(&state->decoder) != 0)
        return -1;
    return 0;
}

int audivane_ldac_round_trip(StereoLdac *state, int16_t *left, int16_t *right)
{
    HANDLE_LDAC enc = &state->encoder;
    const CFG *cfg = &enc->sfinfo.cfg;
    if (cfg->frame_length != state->payload || cfg->smplrate_id != LDAC_SMPLRATEID_1 ||
        cfg->chconfig_id != LDAC_CHCONFIGID_ST || cfg->ch != 2)
        return -1;

    char *pcm[] = {(char *)left, (char *)right};
    uint8_t *packet = state->packet;
    int written = 0;
    if (ldaclib_encode(enc, pcm, LDAC_SMPL_FMT_S16, packet + LDAC_FRMHDRBYTES,
                       &written) != LDAC_S_OK || written != state->payload)
        return -1;

    // The header packer also writes two padding bytes. Keep them off payload.
    uint8_t header[LDAC_FRMHDRBYTES + 2] = {0};
    if (ldaclib_set_frame_header(enc, header, cfg->smplrate_id, cfg->chconfig_id,
                                 written, cfg->frame_status) != LDAC_S_OK)
        return -1;
    memcpy(packet, header, LDAC_FRMHDRBYTES);

    const int bytes = written + LDAC_FRMHDRBYTES;
    int used = 0;
    if (ldacDecode(&state->decoder, packet, bytes, state->decoded, &used) != 0 ||
        used != bytes || state->decoder.frame.frameSamples != LDAC_1FSLSU ||
        state->decoder.frame.channelCount != 2)
        return -1;

    for (int i = 0; i < LDAC_1FSLSU; ++i) {
        left[i] = state->decoded[2 * i];
        right[i] = state->decoded[2 * i + 1];
    }
    return 0;
}
