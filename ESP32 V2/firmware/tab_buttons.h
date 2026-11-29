#pragma once
#include <stdint.h>

// GPIO evidence only. No gestures, action timers or product policy.
class ButtonDebounce {
  bool raw = false, stable = false;
  uint32_t changed = 0;
public:
  bool sample(uint32_t now, bool value) {
    if (value != raw) { raw = value; changed = now; }
    if (uint32_t(now - changed) >= 25) stable = raw;
    return stable;
  }
};
class RawButtons {
  bool initialized = false;
  uint8_t previous = 0;
  uint32_t watermark = 0, snapshotAt = 0;
public:
  void reset() { initialized = false; watermark = 0; }
  template<class Emit> void sample(uint32_t now, uint8_t state, Emit emit) {
    if (!initialized) {
      initialized = true; previous = state; snapshotAt = now;
      emit(false, watermark, now, state);
    } else if (state != previous) {
      previous = state; snapshotAt = now;
      emit(true, ++watermark, now, state);
    } else if (uint32_t(now - snapshotAt) >= 25) {
      snapshotAt = now; emit(false, watermark, now, state);
    }
  }
};
