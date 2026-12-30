#include "codecs.h"

#include <math.h>
#include <stdlib.h>
#include <libavcodec/avcodec.h>

enum { RATE = 48000, BLOCK = 256 };

typedef struct {
    AVCodecContext *encoder, *decoder;
    AVFrame *input, *decoded;
    AVPacket *packet;
    int filled;
} Stream;

void avlive_close(void *state)
{
    Stream *s = state;
    if (!s)
        return;
    av_packet_free(&s->packet);
    av_frame_free(&s->decoded);
    av_frame_free(&s->input);
    avcodec_free_context(&s->decoder);
    avcodec_free_context(&s->encoder);
    free(s);
}

static int supported(int kind, int kbps)
{
    if (kind < AAC || kind > OGG_VORBIS)
        return 0;
    switch (kbps) {
    case 48: case 80:
        return kind == AAC;
    case 224: case 384:
        return kind == MP2;
    case 64: case 96: case 128: case 160: case 192: case 256: case 320:
        return 1;
    default:
        return 0;
    }
}

void *avlive_open(int kind, int kbps)
{
    static const char *const encoders[] = { NULL, "aac", "libmp3lame", "mp2", "libvorbis" };
    static const char *const decoders[] = { NULL, "aac", "mp3float", "mp2float", "vorbis" };
    if (!supported(kind, kbps))
        return NULL;
    const AVCodec *encoder = avcodec_find_encoder_by_name(encoders[kind]);
    const AVCodec *decoder = avcodec_find_decoder_by_name(decoders[kind]);
    if (!encoder || !decoder)
        return NULL;

    Stream *s = calloc(1, sizeof(*s));
    if (!s)
        return NULL;
    AVCodecParameters *params = avcodec_parameters_alloc();
    AVCodecContext *enc = s->encoder = avcodec_alloc_context3(encoder);
    AVCodecContext *dec = s->decoder = avcodec_alloc_context3(decoder);
    AVFrame *in = s->input = av_frame_alloc();
    s->decoded = av_frame_alloc();
    s->packet = av_packet_alloc();
    if (!params || !enc || !dec || !in || !s->decoded || !s->packet)
        goto fail;

    // Live streams intentionally close without draining the encoder queue.
    enc->log_level_offset = AV_LOG_INFO - AV_LOG_ERROR;
    enc->thread_count = dec->thread_count = 1;
    enc->sample_rate = RATE;
    enc->time_base = dec->pkt_timebase = (AVRational){ 1, RATE };
    enc->ch_layout = (AVChannelLayout)AV_CHANNEL_LAYOUT_STEREO;
    enc->bit_rate = kbps * 1000;
    enc->sample_fmt = kind == MP2 ? AV_SAMPLE_FMT_S16 : AV_SAMPLE_FMT_FLTP;
    // FFmpeg 9 transfers initial_padding to decoder delay via the codec
    // parameters. Its decoder consumes that priming, including LAME's skip
    // metadata and Vorbis's first overlap block. A second trim loses audio.
    if (avcodec_open2(enc, encoder, NULL) < 0 || enc->frame_size <= 0 ||
        avcodec_parameters_from_context(params, enc) < 0 ||
        avcodec_parameters_to_context(dec, params) < 0 ||
        avcodec_open2(dec, decoder, NULL) < 0)
        goto fail;
    avcodec_parameters_free(&params);

    in->nb_samples = enc->frame_size;
    in->format = enc->sample_fmt;
    in->sample_rate = RATE;
    in->ch_layout = (AVChannelLayout)AV_CHANNEL_LAYOUT_STEREO;
    in->pts = 0;
    if (av_frame_get_buffer(in, 0) < 0)
        goto fail;
    return s;

fail:
    avcodec_parameters_free(&params);
    avlive_close(s);
    return NULL;
}

static int decode(Stream *s, float *out, int capacity)
{
    AVFrame *frame = s->decoded;
    int count = 0;
    int ret = avcodec_send_packet(s->decoder, s->packet);
    av_packet_unref(s->packet);
    if (ret < 0)
        return -1;
    while ((ret = avcodec_receive_frame(s->decoder, frame)) == 0) {
        if (frame->format != AV_SAMPLE_FMT_FLTP || frame->ch_layout.nb_channels != 2 ||
            frame->sample_rate != RATE)
            return -1;
        if (frame->nb_samples > capacity - count)
            return -1;
        const float *left = (const float *)frame->data[0];
        const float *right = (const float *)frame->data[1];
        for (int i = 0; i < frame->nb_samples; ++i) {
            if (!isfinite(left[i]) || !isfinite(right[i]))
                return -1;
            out[2 * count] = left[i];
            out[2 * count + 1] = right[i];
            ++count;
        }
    }
    return ret == AVERROR(EAGAIN) ? count : -1;
}

static void append(AVFrame *dst, int offset, const float *src, int frames)
{
    if (dst->format == AV_SAMPLE_FMT_S16) {
        int16_t *pcm = (int16_t *)dst->data[0] + 2 * offset;
        for (int i = 0; i < 2 * frames; ++i)
            pcm[i] = (int16_t)lrintf(av_clipf(src[i] * 32768.f, -32768.f, 32767.f));
    } else {
        for (int ch = 0; ch < 2; ++ch) {
            float *plane = (float *)dst->data[ch] + offset;
            for (int i = 0; i < frames; ++i)
                plane[i] = src[2 * i + ch];
        }
    }
}

int avlive_push(void *state, const float *in, int frames, float *out, int capacity)
{
    Stream *s = state;
    if (!s || !in || !out || frames != BLOCK || capacity < 0)
        return -1;
    for (int i = 0; i < 2 * frames; ++i)
        if (!isfinite(in[i]))
            return -1;

    int count = 0;
    AVFrame *frame = s->input;
    while (frames) {
        if (!s->filled && av_frame_make_writable(frame) < 0)
            return -1;
        int n = FFMIN(frames, frame->nb_samples - s->filled);
        append(frame, s->filled, in, n);
        s->filled += n;
        in += 2 * n;
        frames -= n;
        if (s->filled < frame->nb_samples)
            break;

        if (avcodec_send_frame(s->encoder, frame) < 0)
            return -1;
        frame->pts += frame->nb_samples;
        s->filled = 0;
        int ret;
        while ((ret = avcodec_receive_packet(s->encoder, s->packet)) == 0) {
            int produced = decode(s, out + 2 * count, capacity - count);
            if (produced < 0)
                return -1;
            count += produced;
        }
        if (ret != AVERROR(EAGAIN))
            return -1;
    }
    return count;
}
