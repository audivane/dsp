#ifndef AUDIVANE_LIVE_CODECS_H
#define AUDIVANE_LIVE_CODECS_H

enum { AAC = 1, MP3 = 2, MP2 = 3, OGG_VORBIS = 4 };

// One state per worker. All lengths are stereo frames at 48 kHz.
// Push 256 interleaved floats per channel, with room for 16384 output frames.
// Returns frames produced (zero during buffering). Discard the state on -1.
// Closing drops any buffered tail.
void *avlive_open(int kind, int kbps);
int avlive_push(void *state, const float *in, int frames, float *out, int capacity);
void avlive_close(void *state);

#endif
