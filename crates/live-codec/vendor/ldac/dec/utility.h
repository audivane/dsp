#pragma once

#include <stdint.h>
#include <math.h>

#define FALSE 0
#define TRUE 1

#ifndef M_PI
#define M_PI 3.14159265358979323846
#endif

#include <limits.h>

static inline int Max(int a, int b) { return a > b ? a : b; }
static inline int Min(int a, int b) { return a > b ? b : a; }

static inline uint32_t BitReverse32(uint32_t value, int bitCount)
{
	value = ((value & 0xaaaaaaaa) >> 1) | ((value & 0x55555555) << 1);
	value = ((value & 0xcccccccc) >> 2) | ((value & 0x33333333) << 2);
	value = ((value & 0xf0f0f0f0) >> 4) | ((value & 0x0f0f0f0f) << 4);
	value = ((value & 0xff00ff00) >> 8) | ((value & 0x00ff00ff) << 8);
	value = (value >> 16) | (value << 16);
	return bitCount == 0 ? 0 : value >> (32 - bitCount);
}

static inline int32_t SignExtend32(int32_t value, int bits)
{
	const int32_t sign = 1 << (bits - 1);
	return (value ^ sign) - sign;
}

static inline int16_t Clamp16(int value)
{
	if (value > SHRT_MAX)
		return SHRT_MAX;
	if (value < SHRT_MIN)
		return SHRT_MIN;
	return (int16_t)value;
}

static inline int Round(double x)
{
	x += 0.5;
	return (int)x - (x < (int)x);
}
