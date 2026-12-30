#pragma once

#include "bit_reader.h"

typedef struct
{
	const unsigned char* Bits;
	const unsigned short* Codes;
	unsigned char* Lookup;
	const int Length;
	const int ValueCount;
	const int ValueCountPower;
	const int ValueBits;
	const int ValueMax;
	const int MaxBitSize;
} HuffmanCodebook;

int ldacdec_ReadHuffmanValue(const HuffmanCodebook* huff, BitReaderCxt* br, int isSigned);
extern HuffmanCodebook ldacdec_HuffmanScaleFactorsUnsigned[7];
extern HuffmanCodebook ldacdec_HuffmanScaleFactorsSigned[6];

void ldacdec_InitHuffmanCodebooks(void);
