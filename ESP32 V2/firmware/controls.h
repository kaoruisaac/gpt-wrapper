#pragma once
// Main-loop-owned control state. Audio worker only reads published snapshots.
bool runtimeArmed=false,dictationReady=false,submitReady=false,permitted=false;
bool captureRequested=false,baselinePending=false,grantReceived=false;
uint32_t pressSeq=0,segmentSeq=0,comboSeq=0;
bool suppressSend=false,submitArmed=false;
String controlMode="IDLE";
bool audioLeaseCurrent(uint32_t now){return grantReceived&&now-lastG<1200&&now-lastAck<2000;}
struct PendingControl {
  String packet;
  String ack;
  uint32_t seq=0,at=0,sent=0;
  uint8_t attempts=0;
  bool queued=false,rawEdge=false,baseline=false,reset=false;
  Traffic traffic=Traffic::Reliable;
};
// Keep the baseline immutable and separate from both periodic slots.
constexpr size_t RELIABLE_CONTROL_SLOTS=64, STATE_SLOT=64, LEGACY_RAW_SLOT=65, BASELINE_SLOT=66;
PendingControl controls[67];
void clearControls(){for(auto &c:controls)c=PendingControl();baselinePending=false;}
bool hasPendingControl(){
  if(baselinePending)return true;
  for(size_t i=0;i<RELIABLE_CONTROL_SLOTS;++i)if(controls[i].seq)return true;
  return false;
}
void closeRuntime(){
  permitted=false;captureRequested=false;dictationReady=false;submitReady=false;runtimeArmed=false;submitArmed=false;
  grantReceived=false;
  rawButtons.reset();
  pressSeq=segmentSeq=comboSeq=0;suppressSend=false;controlMode="IDLE";clearControls();
}
void controlSent(uint32_t ticket,uint32_t now){
  if(!ticket)return;
  for(auto &c:controls)if(c.seq==ticket){
    c.queued=false;c.sent=now;
    if(c.attempts++)++controlStats.retries;
    return;
  }
}
void sendPending(PendingControl &c){
  c.queued=true;
  send(c.packet,hostIP,hostPort,c.traffic,c.seq);
}
void controlEvent(const char *action){
  if(!authenticated||!versionOK)return;
  String a(action);
  const bool management=record.state!=PAIRED||bleOn||(record.transport==RuntimeTransport::Ble&&!grantReceived);
  if(management&&a!="STATE")return;
  const bool state=a=="STATE", optional=a.startsWith("BUTTON_SAMPLE:");
  const bool edge=a.startsWith("BUTTON_EDGE:"), baseline=a.startsWith("BUTTON_BASELINE:");
  if(state&&optimizedHost&&controls[STATE_SLOT].seq)return;
  if(seq>=0xffffffef){runtimeFailure("control_sequence_exhausted");return;}
  const uint32_t next=++seq;
  if(a=="DOWN"){pressSeq=segmentSeq=next;comboSeq=0;suppressSend=false;}
  if(a=="COMBO_BEGIN"){comboSeq=next;suppressSend=true;}
  if(a=="COMBO_RESUME")segmentSeq=next;
  String base="X1|E|"+device+"|"+dn+"|"+hn+"|"+String(next)+"|"+a+"|"+
    String(management?0:(ptt&&(controlMode=="TALK"||controlMode=="COMBO")))+"|"+String(management?0:submit)+"|"+(management?String("IDLE"):controlMode)+"|"+
    String(management?0:pressSeq)+"|"+String(management?0:segmentSeq)+"|"+String(management?0:comboSeq)+"|"+String(management?0:suppressSend);
  if(optional){
    send(sign(base),hostIP,hostPort,Traffic::Snapshot);
    return;
  }
  int slot=-1;
  if(state)slot=STATE_SLOT;
  else if(baseline)slot=BASELINE_SLOT;
  else if(a.startsWith("BUTTON_STATE:"))slot=LEGACY_RAW_SLOT;
  else for(size_t i=0;i<RELIABLE_CONTROL_SLOTS;i++)if(!controls[i].seq){slot=i;break;}
  if(slot<0){runtimeFailure("reliable_slots_overflow");return;}
  const Traffic traffic=state||a=="RESET"||a=="UP"||a=="COMBO_END"?Traffic::Deadline:Traffic::Reliable;
  auto &pending=controls[slot];
  pending={sign(base),String("X1|A")+base.substring(4),next,millis(),0,0,false,edge,baseline,a=="RESET",traffic};
  if(baseline)baselinePending=true;
  if(edge&&optimizedHost){discardBleSnapshot();return;}
  if(a=="DOWN"||a=="COMBO_RESUME"){
    permitted=false;
    captureRequested=rawPtt&&!rawSubmit&&dictationReady&&runtimeArmed&&audioLeaseCurrent(millis());
    publishAudio();
  }
  sendPending(pending);
}
bool decimal(const String &s,uint32_t &out){
  if(!s.length()||s.length()>10)return false;char *end=nullptr;unsigned long n=strtoul(s.c_str(),&end,10);
  if(*end||n>=0xfffffff0||String(n)!=s)return false;out=n;return true;
}
void controlAck(const String &base,uint32_t now){
  for(auto &c:controls)if(c.seq&&c.attempts&&now-c.at<1200&&base==c.ack){
    lastAck=now;
    controlStats.ackMax=max(controlStats.ackMax,uint32_t(now-c.sent));
    if(c.baseline)baselinePending=false;
    if(c.reset)resetAcknowledged=true;
    c=PendingControl();
    return;
  }
}
void controlPermission(String f[],const String &packet,int cut,uint32_t now){
  uint32_t hs,ss,p,s;
  if(!decimal(f[5],hs)||!hs||!decimal(f[6],ss)||ss>seq||!decimal(f[7],p)||!decimal(f[8],s)||p!=pressSeq||s!=segmentSeq||
      (f[9]!="0"&&f[9]!="1")||(f[10]!="0"&&f[10]!="1")||(f[11]!="0"&&f[11]!="1"))return;
  if(hs>hseq){
    hseq=hs;lastG=now;grantReceived=true;
    bool active=record.state==PAIRED&&!bleOn;
    dictationReady=active&&f[9]=="1";submitReady=active&&f[10]=="1";
    const bool wasPermitted=permitted;
    permitted=active&&dictationReady&&f[11]=="1"&&ss>=segmentSeq&&ptt&&!submit&&controlMode=="TALK";
    // A zero before the first grant can also mean that Host is preparing dictation.
    if(!dictationReady||(wasPermitted&&!permitted))captureRequested=false;
    if(!dictationReady&&pressSeq&&ptt){runtimeArmed=false;permitted=false;}
    publishAudio();
  }
  send(sign("X1|K"+packet.substring(4,cut)),hostIP,hostPort,Traffic::Deadline);
}
void controlTick(uint32_t now){
  if(grantReceived&&now-lastG>=1200&&!resetRequested){runtimeFailure("grant_timeout");return;}
  for(size_t i=0;i<67;++i){
    auto &c=controls[i];
    if(!c.seq)continue;
    if(now-c.at>=1200){
      runtimeFailure(c.baseline?"baseline_ack_timeout":c.rawEdge?"edge_ack_timeout":
        i==STATE_SLOT?"state_ack_timeout":c.reset?"reset_ack_timeout":"control_ack_timeout");
      return;
    }
    if(c.queued||(c.rawEdge&&optimizedHost&&(baselinePending||!c.attempts)))continue;
    if(!c.attempts||(now-c.sent>=180&&c.attempts<5)){
      sendPending(c);
      if(!authenticated)return;
    }
  }
  if(optimizedHost&&!baselinePending){
    // ACKs can free holes in the array while the baseline is outstanding.
    // Release buffered edges by their original sequence rather than slot index.
    for(int budget=0;budget<4;++budget){
      PendingControl *next=nullptr;
      for(auto &c:controls)if(c.rawEdge&&!c.queued&&!c.attempts&&(!next||c.seq<next->seq))next=&c;
      if(!next)break;
      sendPending(*next);
      if(!authenticated||!runtimeTransportReady())return;
    }
  }
  if(!resetRequested&&now-lastState>=400){
    lastState=now;
    controlEvent("STATE");
  }
}
