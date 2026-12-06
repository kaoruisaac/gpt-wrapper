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
  uint32_t watermark = 0, snapshotAt = 0, changedAt = 0;
  bool burst = false;
public:
  void reset() { initialized = false; watermark = 0; burst = false; }
  template<class Emit> void sample(uint32_t now, uint8_t state, bool optimized, Emit emit) {
    if (!initialized) {
      initialized = true; previous = state; snapshotAt = now;
      emit(false, true, watermark, now, state);
    } else if (state != previous) {
      previous = state; snapshotAt = changedAt = now; burst = true;
      emit(true, false, ++watermark, now, state);
    } else {
      // Include one sample strictly after the inclusive 100 ms arbitration window.
      if (burst && uint32_t(snapshotAt - changedAt) >= 125) burst = false;
      const uint32_t interval = !optimized || burst ? 25 : (state & 7) ? 100 : 500;
      if (uint32_t(now - snapshotAt) >= interval) {
        snapshotAt = now; emit(false, false, watermark, now, state);
      }
    }
  }
};
