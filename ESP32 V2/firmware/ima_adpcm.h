#pragma once
#include <stddef.h>
#include <stdint.h>

namespace ImaAdpcm {
constexpr size_t SAMPLES = 320;
constexpr size_t BLOCK = 4 + SAMPLES / 2;
constexpr int16_t STEPS[] = {
  7,8,9,10,11,12,13,14,16,17,19,21,23,25,28,31,34,37,41,45,50,55,60,66,73,80,88,97,107,118,
  130,143,157,173,190,209,230,253,279,307,337,371,408,449,494,544,598,658,724,796,876,963,1060,
  1166,1282,1411,1552,1707,1878,2066,2272,2499,2749,3024,3327,3660,4026,4428,4871,5358,5894,
  6484,7132,7845,8630,9493,10442,11487,12635,13899,15289,16818,18500,20350,22385,24623,27086,
  29794,32767
};
constexpr int8_t INDEX_DELTA[] = {-1,-1,-1,-1,2,4,6,8};
inline int32_t clamp(int32_t value, int32_t low, int32_t high) {
  return value < low ? low : value > high ? high : value;
}
inline int32_t sample(const uint8_t *pcm) {
  const int32_t bits = pcm[0] | (uint16_t(pcm[1]) << 8);
  return bits < 32768 ? bits : bits - 65536;
}

// PCM is signed 16-bit LE. Each block transmits its own predictor and index.
inline bool encode(const uint8_t (&pcm)[SAMPLES * 2], uint8_t &index, uint8_t (&out)[BLOCK]) {
  if (index > 88) return false;
  out[0] = pcm[0];
  out[1] = pcm[1];
  out[2] = index;
  out[3] = 0;
  int32_t predictor = sample(pcm);
  for (size_t i = 1; i < SAMPLES; ++i) {
    const int32_t step = STEPS[index];
    int32_t magnitude = sample(pcm + 2*i) - predictor;
    uint8_t code = magnitude < 0 ? 8 : 0;
    if (code) magnitude = -magnitude;
    int32_t delta = step >> 3;
    for (unsigned bit = 0; bit < 3; ++bit) {
      const int32_t threshold = step >> bit;
      if (magnitude >= threshold) {
        magnitude -= threshold;
        delta += threshold;
        code |= 4 >> bit;
      }
    }
    predictor = clamp(predictor + ((code & 8) ? -delta : delta), -32768, 32767);
    index = uint8_t(clamp(int32_t(index) + INDEX_DELTA[code & 7], 0, 88));
    uint8_t &packed = out[4 + (i-1)/2];
    if (i & 1) packed = code;
    else packed |= code << 4;
  }
  return true;
}
}
