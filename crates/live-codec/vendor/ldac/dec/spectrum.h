#ifndef _SPECTRUM_H_
#define _SPECTRUM_H_

#include "ldacdec.h"
#include "bit_reader.h"

int ldacdec_decodeSpectrum( channel_t *this, BitReaderCxt *br );
int ldacdec_decodeSpectrumFine( channel_t *this, BitReaderCxt *br );

void ldacdec_dequantizeSpectra( channel_t *this );
void ldacdec_scaleSpectrum(channel_t* this);

#endif // _SPECTRUM_H_
