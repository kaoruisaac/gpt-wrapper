#include "../ESP32 V2/firmware/tab_buttons.h"
#include <cassert>
#include <vector>
#include <iostream>
struct Event {
  bool edge, baseline; uint32_t water, time; uint8_t state;
};
struct Fixture {
  RawButtons buttons;
  std::vector<Event> events;
  void sample(uint32_t t, uint8_t state) {
    buttons.sample(t, state, false, [&](bool edge, bool baseline, uint32_t water, uint32_t time, uint8_t state) {
      events.push_back({edge, baseline, water, time, state});
    });
  }
};
int main() {
  // Independent 25ms debounce: chatter on Switch cannot postpone Submit.
  ButtonDebounce submit, sw;
  assert(!submit.sample(0,true)); assert(!submit.sample(24,true));
  assert(!sw.sample(24,true)); assert(submit.sample(25,true));
  assert(!sw.sample(48,true)); assert(sw.sample(49,true));
  assert(submit.sample(50,false)); assert(submit.sample(74,false));
  assert(!submit.sample(75,false));
  ButtonDebounce bounce;
  bounce.sample(0,true); bounce.sample(10,false); bounce.sample(20,true);
  assert(!bounce.sample(44,true)); assert(bounce.sample(45,true));
  // Clock wrap during debounce and periodic snapshot.
  ButtonDebounce wrap;
  assert(!wrap.sample(0xfffffff0,true)); assert(!wrap.sample(8,true));
  assert(wrap.sample(9,true));
  { Fixture f; f.sample(0xfffffff0,0); f.sample(8,0); assert(f.events.size()==1);
    f.sample(9,0); assert(f.events.size()==2 && !f.events.back().edge && f.events.back().time==9); }
  // Every atomic debounced transition survives, including simultaneous edges,
  // releases and safety inhibit. No product threshold changes raw output.
  for(uint32_t gap:{0u,99u,100u,101u,399u,400u,401u}) {
    for(uint8_t first:{2,4}) {
      Fixture f; f.sample(0,0); f.sample(10,first); f.sample(10+gap,6);
      f.sample(11+gap,2); f.sample(12+gap,0);
      assert(f.events.size()==5);
      for(size_t i=1;i<f.events.size();i++) assert(f.events[i].edge && f.events[i].water==i);
      assert(f.events[1].time==10 && f.events[2].time==10+gap);
      assert(f.events[3].state==2 && f.events[4].state==0);
    }
  }
  { Fixture f; f.sample(0,0); f.sample(1,6); f.sample(2,15); f.sample(3,0);
    assert(f.events.size()==4 && f.events[1].state==6 && f.events[2].state==15);
    f.sample(27,0); assert(f.events.size()==4); f.sample(28,0);
    assert(!f.events.back().edge && f.events.back().water==3); }
  // Reconnection reports true held state, without a fabricated released edge.
  // Host owns all-released arm; firmware has no gesture decision to replay.
  { Fixture f; f.sample(0,6); f.buttons.reset(); f.sample(10,6);
    assert(!f.events.back().edge && f.events.back().baseline && f.events.back().water==0 && f.events.back().state==6);
    f.sample(20,0); assert(f.events.back().edge && f.events.back().water==1); }
  std::cout << "ESP32 raw GPIO/debounce evidence: PASS\n";
}
