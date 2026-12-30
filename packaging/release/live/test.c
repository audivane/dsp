#include "codecs.h"

#include <assert.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

// Compile with -DLONG_RUN for 64 seconds per rate and a silent start.
enum { BLOCK = 256, CAP = 16384, SWEEP = 8192 };
#ifdef LONG_RUN
enum { LENGTH = BLOCK * 12000, START = LENGTH / 8 };
#else
enum { LENGTH = BLOCK * 768, START = 0 };
#endif
static float input[2 * LENGTH], output[2 * (LENGTH + CAP)];

static void stimulus(void)
{
    // Exercise the bit reservoir and changes between short and long windows.
    // Include sustained silence before the second pair of channel markers.
    uint32_t random = 1;
    for (int i = LENGTH / 4; i < LENGTH / 2; ++i) {
        if (i < LENGTH / 3 && i % 3079 >= 96)
            continue;
        for (int ch = 0; ch < 2; ++ch) {
            random = random * 1664525u + 1013904223u;
            input[2 * i + ch] = (random / 4294967296.0 - 0.5) * 0.7;
        }
    }
    for (int i = LENGTH / 2; i < LENGTH * 11 / 16; ++i) {
        float v = 0.8 * sin(i * .019);
        input[2 * i] = v;
        input[2 * i + 1] = i % 32768 < 16384 ? -v : v;
    }
    for (int i = 0; i < SWEEP; ++i) {
        double t = (double)i / SWEEP;
        for (int ch = 0; ch < 2; ++ch) {
            double f = ch ? 4000 - 1700 * t : 300 + 2200 * t;
            float x = 0.25 * sin(6.283185307179586 * i * f / 48000);
            input[2 * (START + i) + ch] = input[2 * (3 * LENGTH / 4 + i) + ch] = x;
        }
    }
}

static void check_alignment(int start, int ch)
{
    double peak = 0;
    int lag = 0;
    for (int shift = -2048; shift <= 2048; ++shift) {
        double dot = 0;
        for (int i = start + 2048; i < start + SWEEP - 2048; i += 4)
            dot += input[2 * i + ch] * output[2 * (i + shift) + ch];
        if (dot > peak) {
            lag = shift;
            peak = dot;
        }
    }
    if (lag || peak < 10) {
        fprintf(stderr, "frame %d channel %d: lag %d, peak %g\n", start, ch, lag, peak);
        exit(1);
    }
}

// Regression limits for backlog after each push, excluding worker scheduling.
static int pending_limit(int kind, int kbps)
{
    // Before the next packet emits, the worker has also taken that packet.
    // Match the pre-emission bounds in worker.rs, less one 256-frame push.
    if (kind == MP3) {
        if (kbps == 64)
            return 8145 - BLOCK;
        if (kbps == 96)
            return 6993 - BLOCK;
        return (kbps <= 160 ? 5841 : 4689) - BLOCK;
    }
    static const int budget[] = { [AAC] = 3072, [MP2] = 1761, [OGG_VORBIS] = 3776 };
    return budget[kind] - BLOCK;
}

static void stream(int kind, int kbps, const float *samples, int length, const char *scenario)
{
    printf("kind=%d kbps=%d %s ", kind, kbps, scenario);
    fflush(stdout);
    void *state = avlive_open(kind, kbps);
    assert(state);
    int limit = pending_limit(kind, kbps);
    int received = 0, max_pending = 0, max_burst = 0, first = 0;
    for (int i = 0; i < length; i += BLOCK) {
        int n = avlive_push(state, samples + 2 * i, BLOCK, output + 2 * received, CAP);
        assert(n >= 0 && n <= CAP);
        received += n;
        int pending = i + BLOCK - received;
        if (pending < 0 || pending > limit) {
            fprintf(stderr, "frame %d: pending %d outside [0, %d]\n", i + BLOCK, pending, limit);
            exit(1);
        }
        if (pending > max_pending)
            max_pending = pending;
        if (n > max_burst)
            max_burst = n;
        if (n && !first)
            first = i + BLOCK;
    }
    avlive_close(state);
    printf("first=%d max_pending=%d max_burst=%d\n", first, max_pending, max_burst);
    for (int i = 0; i < 2 * received; ++i)
        assert(isfinite(output[i]));
}

static void exercise(int kind, int kbps)
{
    stream(kind, kbps, input, LENGTH, "mixed");
    for (int ch = 0; ch < 2; ++ch) {
        check_alignment(START, ch);
        check_alignment(3 * LENGTH / 4, ch);
    }
}

static void mp3_starts(int kbps)
{
    // A fresh reservoir for each case. Leave enough tail to decode the burst.
    enum { QUIET = 48 * BLOCK, TAIL = 48 * BLOCK };
    static float samples[2 * (QUIET + TAIL)];
    for (int i = 0; i < 96; ++i) {
        float x = 0.8 * sin(i * .21);
        samples[2 * (QUIET + i)] = samples[2 * (QUIET + i) + 1] = x;
    }
    for (int start = QUIET; start >= 0; start -= QUIET) {
        const float *src = samples + 2 * (QUIET - start);
        stream(MP3, kbps, src, start + TAIL, start ? "silent-start" : "transient-start");
        for (int ch = 0; ch < 2; ++ch) {
            double dot = 0;
            for (int i = start; i < start + 96; ++i)
                dot += src[2 * i + ch] * output[2 * i + ch];
            assert(dot > 10);
        }
    }
}

int main(void)
{
    stimulus();
    assert(!avlive_open(0, 128) && !avlive_open(5, 128));
    assert(!avlive_open(MP3, 48) && !avlive_open(AAC, 384));
    avlive_close(NULL);
    assert(avlive_push(NULL, input, BLOCK, output, CAP) == -1);
    void *state = avlive_open(MP2, 128);
    assert(state);
    assert(avlive_push(state, input, BLOCK - 1, output, CAP) == -1);
    avlive_close(state);
    state = avlive_open(MP2, 128);
    assert(state);
    float invalid[2 * BLOCK] = { NAN };
    assert(avlive_push(state, invalid, BLOCK, output, CAP) == -1);
    avlive_close(state);
    state = avlive_open(MP2, 128);
    assert(state);
    float guard[2] = { 1, 2 };
    for (int i = 0; i < 4; ++i)
        assert(avlive_push(state, input, BLOCK, guard, 0) == 0);
    assert(avlive_push(state, input, BLOCK, guard, 0) == -1);
    assert(guard[0] == 1 && guard[1] == 2);
    avlive_close(state);

    const int rates[] = { 64, 96, 128, 160, 192, 256, 320 };
    for (int kind = AAC; kind <= OGG_VORBIS; ++kind) {
        for (size_t i = 0; i < sizeof(rates) / sizeof(rates[0]); ++i)
            exercise(kind, rates[i]);
    }
    for (size_t i = 0; i < sizeof(rates) / sizeof(rates[0]); ++i)
        mp3_starts(rates[i]);
    exercise(AAC, 48);
    exercise(AAC, 80);
    exercise(MP2, 224);
    exercise(MP2, 384);
    return 0;
}
