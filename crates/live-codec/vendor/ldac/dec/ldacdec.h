#ifndef __LDACDEC_H_
#define __LDACDEC_H_

#define MAX_QUANT_UNITS     (34)
#define MAX_FRAME_SAMPLES   (256)

#include "log.h"
#include "imdct.h"

typedef struct Frame frame_t;
typedef struct Channel channel_t;

struct Channel {
    frame_t *frame;
    int scaleFactorMode;
    int scaleFactorBitlen;
    int scaleFactorOffset;
    int scaleFactorWeight;

    int scaleFactors[MAX_QUANT_UNITS];

    int precisions[MAX_QUANT_UNITS];
    int precisionsFine[MAX_QUANT_UNITS];
    int precisionMask[MAX_QUANT_UNITS];

    int quantizedSpectra[MAX_FRAME_SAMPLES];
    int quantizedSpectraFine[MAX_FRAME_SAMPLES];

    float spectra[MAX_FRAME_SAMPLES];
    float pcm[MAX_FRAME_SAMPLES];
    Mdct mdct;
};

struct Frame {
    int sampleRateId;
    int channelConfigId;
    int frameLength;
    int frameStatus;
    int frameSamplesPower;
    int frameSamples;

    int nbrBands;

    // gradient data
    int gradient[50];
    int gradientMode;
    int gradientStartUnit;
    int gradientEndUnit;
    int gradientStartValue;
    int gradientEndValue;
    int gradientBoundary;

    int quantizationUnitCount;

    int channelCount;
    channel_t channels[2];
};

typedef struct {
    frame_t frame;

} ldacdec_t;

int ldacdecInit( ldacdec_t *this );
int ldacDecode( ldacdec_t *this, const uint8_t *stream, int bytes, int16_t *pcm, int *bytesUsed );

int ldacdecGetSampleRate( ldacdec_t *this );
int ldacdecGetChannelCount( ldacdec_t *this );

#endif // __LDACDEC_H_
