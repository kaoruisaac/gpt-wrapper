#pragma once
// BTF/1 runtime uses the Arduino core's ESP32-S3 NimBLE stack, only after WiFiProv deinit.
#include <BLEDevice.h>
#include <BLEServer.h>
#include <BLE2902.h>
#include <esp_bt.h>
#include <host/ble_gatt.h>
#include <host/ble_gap.h>
#include <host/ble_hs.h>
#include <host/ble_att.h>
#include <nimble/nimble_port.h>
static const char BLE_SERVICE[]="9f7a1000-6d36-4b9a-a3e0-38a02a72b901";
static const char BLE_WRITE[]="9f7a1001-6d36-4b9a-a3e0-38a02a72b901";
static const char BLE_CONTROL[]="9f7a1002-6d36-4b9a-a3e0-38a02a72b901";
static const char BLE_AUDIO[]="9f7a1003-6d36-4b9a-a3e0-38a02a72b901";
struct BleFragment {uint32_t generation;uint16_t size;uint8_t bytes[512];};
struct BleMessage {uint32_t generation=0,epoch=0;uint16_t size=0;uint8_t bytes[768]={};};
QueueHandle_t bleRx=nullptr,bleControlQueue=nullptr,bleAudioQueue=nullptr;
BLEServer *runtimeServer=nullptr;
BLECharacteristic *runtimeControl=nullptr,*runtimeAudio=nullptr;
std::atomic<bool> runtimeBleOn{false},runtimeConnected{false},runtimeFault{false},runtimeCongested{false},bleAudioInFlight{false};
std::atomic<uint32_t> bleGeneration{1};
std::atomic<uint16_t> runtimeConn{0},runtimeMtu{23};
std::atomic<bool> controlSubscribed{false},audioSubscribed{false};
uint32_t bleFrameId=0,bleDrops=0,bleSent=0,bleLastRxId=0,bleAssemblyAt=0;
BleMessage bleControlPending,bleAudioPending;
uint16_t bleControlOffset=0,bleAudioOffset=0,bleControlCapacity=0,bleAudioCapacity=0;
uint8_t bleControlIndex=0,bleAudioIndex=0;
uint32_t bleControlId=0,bleAudioId=0;
struct BleAssembly {uint32_t id=0;uint16_t size=0,used=0;uint8_t count=0,index=0;uint8_t bytes[768]={};};
BleAssembly bleAssembly;
void revoke();
bool bleAudioAllowed(uint32_t generation,uint32_t epoch);
void clearBleQueues(bool resetIds=false){
  if(bleRx)xQueueReset(bleRx);if(bleControlQueue)xQueueReset(bleControlQueue);if(bleAudioQueue)xQueueReset(bleAudioQueue);
  bleAudioInFlight=false;
  bleControlPending.size=bleAudioPending.size=0;bleControlOffset=bleAudioOffset=0;bleControlIndex=bleAudioIndex=0;
  if(bleAssembly.id)bleLastRxId=max(bleLastRxId,bleAssembly.id);bleAssembly={};if(resetIds){bleLastRxId=0;bleFrameId=0;}
}
bool runtimeTransportReady(){
  return record.transport==RuntimeTransport::Wifi ? udpOn&&WiFi.status()==WL_CONNECTED :
    runtimeBleOn.load()&&runtimeConnected.load()&&controlSubscribed.load()&&audioSubscribed.load()&&!runtimeFault.load();
}
bool runtimeKey(uint8_t out[32]){
  if(record.transport==RuntimeTransport::Wifi){memcpy(out,record.key,32);return true;}
  const String context="GPTW-BLE-runtime-v1|"+device+"|"+String(record.tx);
  memset(out,0,32);return mbedtls_md_hmac(mbedtls_md_info_from_type(MBEDTLS_MD_SHA256),record.key,32,(const uint8_t*)context.c_str(),context.length(),out)==0;
}
String bleSeal(const String &packet){
  String base="BT1|runtime|"+String(record.tx)+"|"+packet;
  uint8_t key[32],tag[32];if(!runtimeKey(key)){memset(key,0,32);return "";}
  int result=mbedtls_md_hmac(mbedtls_md_info_from_type(MBEDTLS_MD_SHA256),key,32,(const uint8_t*)base.c_str(),base.length(),tag);
  memset(key,0,32);if(result!=0)return "";
  String out=base+"|"+hexBytes(tag,32);memset(tag,0,32);return out;
}
bool bleOpen(const String &packet,String &out){
  String prefix="BT1|runtime|"+String(record.tx)+"|";int cut=packet.lastIndexOf('|');
  if(!packet.startsWith(prefix)||cut<(int)prefix.length())return false;
  String body=packet.substring(prefix.length(),cut),expected=bleSeal(body);
  if(expected.length()!=packet.length())return false;
  uint8_t diff=0;for(size_t i=0;i<packet.length();i++)diff|=expected[i]^packet[i];
  if(diff)return false;out=body;return true;
}
bool bleSendControl(const String &packet){
  if(!runtimeTransportReady()||!bleControlQueue)return false;
  String sealed=bleSeal(packet);if(!sealed.length()||sealed.length()>768)return false;
  BleMessage message;message.generation=bleGeneration.load();message.size=sealed.length();memcpy(message.bytes,sealed.c_str(),message.size);
  if(xQueueSend(bleControlQueue,&message,0)!=pdTRUE){runtimeFault=true;return false;}return true;
}
bool bleQueueAudio(const uint8_t *packet,size_t size,uint32_t generation,uint32_t epoch){
  if(!bleAudioQueue||size!=688||!runtimeTransportReady()||!bleAudioAllowed(generation,epoch))return false;
  BleMessage message;message.generation=bleGeneration.load();message.epoch=epoch;message.size=size;memcpy(message.bytes,packet,size);
  // One whole encrypted frame at most, including the message currently fragmenting.
  bool expected=false;if(!bleAudioInFlight.compare_exchange_strong(expected,true))return false;
  if(xQueueSend(bleAudioQueue,&message,0)==pdTRUE)return true;bleAudioInFlight=false;return false;
}
class RuntimeServerCallbacks:public BLEServerCallbacks {
  void onConnect(BLEServer *server,ble_gap_conn_desc *desc) override {
    if(runtimeConnected.exchange(true)){server->disconnect(desc->conn_handle);return;}
    runtimeConn=desc->conn_handle;runtimeMtu=ble_att_mtu(desc->conn_handle);controlSubscribed=false;audioSubscribed=false;runtimeCongested=false;++bleGeneration;runtimeFault=true;
    // Request DLE and a low-latency interval; the central owns the final negotiation.
    ble_gap_set_data_len(desc->conn_handle,251,2120);
    ble_gap_upd_params params={};params.itvl_min=6;params.itvl_max=12;params.latency=0;params.supervision_timeout=400;
    ble_gap_update_params(desc->conn_handle,&params);
  }
  void onDisconnect(BLEServer*,ble_gap_conn_desc *desc) override {
    if(desc->conn_handle!=runtimeConn.load())return;
    runtimeConnected=false;controlSubscribed=false;audioSubscribed=false;++bleGeneration;runtimeFault=true;
  }
  void onMtuChanged(BLEServer*,ble_gap_conn_desc *desc,uint16_t mtu) override {
    if(desc->conn_handle==runtimeConn.load())runtimeMtu=mtu;
  }
};
class RuntimeWriteCallbacks:public BLECharacteristicCallbacks {
  void onWrite(BLECharacteristic *ch,ble_gap_conn_desc *desc) override {
    if(desc->conn_handle!=runtimeConn.load())return;
    auto value=ch->getValue();if(value.length()<=12||value.length()>512){runtimeFault=true;return;}
    BleFragment fragment;fragment.generation=bleGeneration.load();fragment.size=value.length();memcpy(fragment.bytes,value.c_str(),fragment.size);
    if(!bleRx||xQueueSend(bleRx,&fragment,0)!=pdTRUE)runtimeFault=true;
  }
  void onSubscribe(BLECharacteristic *ch,ble_gap_conn_desc *desc,uint16_t value) override {
    if(desc->conn_handle!=runtimeConn.load())return;
    const bool enabled=value==1;
    if(ch==runtimeControl)controlSubscribed=enabled;
    if(ch==runtimeAudio)audioSubscribed=enabled;
    if(!enabled)runtimeFault=true;
  }
};
static RuntimeServerCallbacks runtimeServerCallbacks;
static RuntimeWriteCallbacks runtimeWriteCallbacks;
bool startRuntimeBle(){
  if(runtimeBleOn)return true;
  if(!bleRx)bleRx=xQueueCreate(32,sizeof(BleFragment));
  if(!bleControlQueue)bleControlQueue=xQueueCreate(16,sizeof(BleMessage));
  if(!bleAudioQueue)bleAudioQueue=xQueueCreate(1,sizeof(BleMessage));
  if(!bleRx||!bleControlQueue||!bleAudioQueue)return false;
  clearBleQueues(true);runtimeFault=false;runtimeConnected=false;controlSubscribed=false;audioSubscribed=false;
  if(!BLEDevice::init("GPTW_BLE_"+device.substring(6)))return false;
  BLEDevice::setMTU(512);
  runtimeServer=BLEDevice::createServer();if(!runtimeServer)return false;
  runtimeServer->setCallbacks(&runtimeServerCallbacks);
  auto *service=runtimeServer->createService(BLE_SERVICE);if(!service)return false;
  auto *write=service->createCharacteristic(BLE_WRITE,BLECharacteristic::PROPERTY_WRITE);
  runtimeControl=service->createCharacteristic(BLE_CONTROL,BLECharacteristic::PROPERTY_NOTIFY);
  runtimeAudio=service->createCharacteristic(BLE_AUDIO,BLECharacteristic::PROPERTY_NOTIFY);
  if(!write||!runtimeControl||!runtimeAudio)return false;
  write->setCallbacks(&runtimeWriteCallbacks);runtimeControl->setCallbacks(&runtimeWriteCallbacks);runtimeAudio->setCallbacks(&runtimeWriteCallbacks);
  // NimBLE generates CCCD descriptors for notify characteristics.
  service->start();auto *advertising=BLEDevice::getAdvertising();advertising->addServiceUUID(BLE_SERVICE);advertising->setScanResponse(true);
  runtimeBleOn=true;++bleGeneration;BLEDevice::startAdvertising();return true;
}
bool stopRuntimeBle(){
  runtimeBleOn=false;runtimeConnected=false;controlSubscribed=false;audioSubscribed=false;++bleGeneration;
  clearBleQueues();
  if(BLEDevice::getInitialized())BLEDevice::deinit(false); // Never release controller memory: wake must rebuild it.
  runtimeServer=nullptr;runtimeControl=runtimeAudio=nullptr;
  return esp_bt_controller_get_status()==ESP_BT_CONTROLLER_STATUS_IDLE&&!BLEDevice::getInitialized()&&!ble_hs_synced();
}
bool bleReadControl(String &packet){
  BleFragment fragment;
  for(int budget=0;budget<32&&xQueueReceive(bleRx,&fragment,0)==pdTRUE;++budget){
    if(fragment.generation!=bleGeneration.load())continue;
    const uint8_t *b=fragment.bytes;uint32_t id=((uint32_t)b[4]<<24)|((uint32_t)b[5]<<16)|((uint32_t)b[6]<<8)|b[7];
    uint16_t total=((uint16_t)b[10]<<8)|b[11],part=fragment.size-12;uint8_t index=b[8],count=b[9];
    if(b[0]!='B'||b[1]!='T'||b[2]!=1||b[3]!=1||!count||count>128||index>=count||!total||total>768||count>total||id<=bleLastRxId){++bleDrops;continue;}
    if(bleAssembly.id&&millis()-bleAssemblyAt>=200){bleLastRxId=bleAssembly.id;bleAssembly={};++bleDrops;}
    if(!bleAssembly.id){if(index!=0){bleLastRxId=id;++bleDrops;continue;}bleAssembly.id=id;bleAssembly.size=total;bleAssembly.count=count;bleAssemblyAt=millis();}
    if(bleAssembly.id!=id||bleAssembly.size!=total||bleAssembly.count!=count||bleAssembly.index!=index||bleAssembly.used+part>total){bleLastRxId=max(id,bleAssembly.id);bleAssembly={};++bleDrops;continue;}
    memcpy(bleAssembly.bytes+bleAssembly.used,b+12,part);bleAssembly.used+=part;++bleAssembly.index;
    if(bleAssembly.index==count){bool complete=bleAssembly.used==total;String sealed((const char*)bleAssembly.bytes,bleAssembly.used);bleLastRxId=id;bleAssembly={};
      if(complete&&bleOpen(sealed,packet))return true;++bleDrops;
    }
  }return false;
}
void serviceRuntimeBle(){
  if(!runtimeBleOn){
    static uint32_t lastStart=0;
    if(record.state==PAIRED&&record.transport==RuntimeTransport::Ble&&!bleOn&&!fatal&&!sleepPreparing&&millis()-lastStart>=5000){
      lastStart=millis();if(!startRuntimeBle()){stopRuntimeBle();Serial.println("[BLE] runtime restart failed; bounded retry");}
    }return;
  }
  if(runtimeFault.exchange(false)){
    static uint32_t observedGeneration=0;uint32_t generation=bleGeneration.load();
    revoke();clearBleQueues(observedGeneration!=generation);observedGeneration=generation;
    if(!runtimeConnected)BLEDevice::startAdvertising();
  }
  if(!runtimeTransportReady()||runtimeCongested)return;
  // Control always preempts audio, even between fragments. Never wait for GATT in this loop.
  for(int budget=0;budget<32&&!runtimeCongested;++budget){
    if(!bleControlPending.size&&xQueueReceive(bleControlQueue,&bleControlPending,0)==pdTRUE){bleControlOffset=bleControlIndex=0;bleControlId=++bleFrameId;bleControlCapacity=min((uint16_t)255,(uint16_t)(max((uint16_t)23,runtimeMtu.load())-15));}
    bool control=bleControlPending.size;
    if(!control&&!bleAudioPending.size&&xQueueReceive(bleAudioQueue,&bleAudioPending,0)==pdTRUE){bleAudioOffset=bleAudioIndex=0;bleAudioId=++bleFrameId;bleAudioCapacity=min((uint16_t)255,(uint16_t)(max((uint16_t)23,runtimeMtu.load())-15));}
    BleMessage &message=control?bleControlPending:bleAudioPending;
    if(!message.size)return;
    if(!bleFrameId){runtimeFault=true;return;}
    uint16_t &offset=control?bleControlOffset:bleAudioOffset;uint8_t &index=control?bleControlIndex:bleAudioIndex;
    uint32_t id=control?bleControlId:bleAudioId;
    if(message.generation!=bleGeneration.load()||(!control&&!bleAudioAllowed(0,message.epoch))){message.size=0;offset=0;if(!control)bleAudioInFlight=false;++bleDrops;continue;}
    uint16_t capacity=control?bleControlCapacity:bleAudioCapacity;
    if(capacity+15>runtimeMtu.load()){if(control)runtimeFault=true;else{message.size=0;bleAudioInFlight=false;++bleDrops;}return;}
    uint16_t length=min(capacity,(uint16_t)(message.size-offset));uint8_t frame[267]={'B','T',1,(uint8_t)(control?1:2)};
    frame[4]=id>>24;frame[5]=id>>16;frame[6]=id>>8;frame[7]=id;frame[8]=index;frame[9]=(message.size+capacity-1)/capacity;frame[10]=message.size>>8;frame[11]=message.size;
    memcpy(frame+12,message.bytes+offset,length);
    os_mbuf *buffer=ble_hs_mbuf_from_flat(frame,length+12);
    const int result=buffer?ble_gatts_notify_custom(runtimeConn.load(),(control?runtimeControl:runtimeAudio)->getHandle(),buffer):BLE_HS_ENOMEM;
    if(result!=0){
      // NimBLE consumes the mbuf even on failure. Control overflow closes the session;
      // audio pressure discards this frame rather than accumulating latency.
      if(control)runtimeFault=true;else {message.size=0;bleAudioInFlight=false;++bleDrops;}return;
    }
    ++index;offset+=length;if(offset==message.size){message.size=0;offset=0;if(!control)bleAudioInFlight=false;++bleSent;}
  }
}
