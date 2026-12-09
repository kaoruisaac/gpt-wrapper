#pragma once
// BTF/1 runtime uses the Arduino core's ESP32-S3 NimBLE stack, only after WiFiProv deinit.
#include <esp_bt.h>
#include "audio_crypto.h"
#include <host/ble_gatt.h>
#include <host/ble_gap.h>
#include <host/ble_hs.h>
#include <host/ble_att.h>
#include <nimble/nimble_port.h>
#include <host/util/util.h>
#include <services/gap/ble_svc_gap.h>
#include <services/gatt/ble_svc_gatt.h>

extern "C" void ble_store_config_init(void);

#define RUNTIME_UUID(slot) BLE_UUID128_INIT(0x01, 0xb9, 0x72, 0x2a, 0xa0, 0x38, 0xe0, 0xa3, 0x9a, 0x4b, 0x36, 0x6d, slot, 0x10, 0x7a, 0x9f)
static const ble_uuid128_t BLE_SERVICE = RUNTIME_UUID(0);
static const ble_uuid128_t BLE_WRITE = RUNTIME_UUID(1);
static const ble_uuid128_t BLE_CONTROL = RUNTIME_UUID(2);
static const ble_uuid128_t BLE_AUDIO = RUNTIME_UUID(3);
#undef RUNTIME_UUID
// Compare on the same device with a diagnostic build. Retain legacy by default
// until physical Mac and Windows evidence supports changing the rollout.
#ifndef GPTW_BLE_ISOLATED_IDENTITY
#define GPTW_BLE_ISOLATED_IDENTITY 0
#endif
#ifndef GPTW_BLE_DIAGNOSTICS
#define GPTW_BLE_DIAGNOSTICS 0
#endif

#if GPTW_BLE_ISOLATED_IDENTITY || GPTW_BLE_DIAGNOSTICS
static ble_addr_t setupOnAirAddress={};
static bool setupOnAirKnown=false;

static void observeSetupConnection(uint16_t conn){
  if(setupOnAirKnown)return;
  ble_gap_conn_desc desc={};
  const int rc=ble_gap_conn_find(conn,&desc);
  if(!rc){
    setupOnAirAddress=desc.our_ota_addr;
    setupOnAirKnown=true;
  }
}
#endif

#if GPTW_BLE_DIAGNOSTICS
static void logBleAddress(const char *event,const ble_addr_t &address){
  const uint8_t *b=address.val; // NimBLE stores the least-significant byte first.
  Serial.printf("[BLE-DIAG] %s ms=%lu type=%u address=%02X:%02X:%02X:%02X:%02X:%02X\n",
    event,(unsigned long)millis(),address.type,b[5],b[4],b[3],b[2],b[1],b[0]);
}
static void logSetupDatabase(){
  static bool logged=false;
  const bool advertising=ble_hs_synced()&&ble_gap_adv_active();
  if(logged||(!advertising&&!setupOnAirKnown))return;
  logged=true;
  // Arduino WiFiProv 3.3.12 default service, in NimBLE host byte order.
  const ble_uuid128_t svc=BLE_UUID128_INIT(0xb4,0xdf,0x5a,0x1c,0x3f,0x6b,0xf4,0xbf,0xea,0x4a,0x82,0x03,0x04,0x90,0x1a,0x02);
  uint16_t serviceHandle=0;
  const int gatt=ble_gatts_find_svc(&svc.u,&serviceHandle);
  Serial.printf("[BLE-DIAG] setup_db generation=1 advertising_active=%u service_rc=%d service_handle=%u\n",advertising,gatt,serviceHandle);
  if(!gatt){
    for(uint8_t slot=0x4f;slot<=0x54;++slot){
      auto chr=svc;chr.value[12]=slot;chr.value[13]=0xff;
      uint16_t definition=0,value=0;
      const int rc=ble_gatts_find_chr(&svc.u,&chr.u,&definition,&value);
      Serial.printf("[BLE-DIAG] setup_chr suffix=ff%02x rc=%d definition=%u value=%u\n",slot,rc,definition,value);
    }
  }
  ble_addr_t addr={};
  int rc=ble_hs_id_infer_auto(0,&addr.type);
  if(!rc)rc=ble_hs_id_copy_addr(addr.type,addr.val,nullptr);
  if(!rc)logBleAddress("setup_advertising_identity",addr);
  else Serial.printf("[BLE-DIAG] setup_advertising_identity rc=%d\n",rc);
}
#endif

#if GPTW_BLE_ISOLATED_IDENTITY
// Only the dedicated namespace stores this value. Ordinary pairing reset clears
// gptw-x1 and Wi-Fi, so the physical device keeps its controller identity.
static esp_err_t loadRuntimeIdentity(const ble_addr_t &setup,uint8_t (&identity)[6]){
  auto valid=[&](const uint8_t *a){
    unsigned ones=__builtin_popcount(a[5]&0x3f);
    for(unsigned i=0;i<5;++i)ones+=__builtin_popcount(a[i]);
    return (a[5]&0xc0)==0xc0 && ones>0 && ones<46 && memcmp(a,setup.val,6)!=0;
  };
  nvs_handle_t h;
  esp_err_t rc=nvs_open("gptw-ble-id",NVS_READWRITE,&h);
  if(rc!=ESP_OK)return rc;
  size_t len=sizeof(identity);
  rc=nvs_get_blob(h,"runtime-v1",identity,&len);
  if(rc==ESP_ERR_NVS_NOT_FOUND){
    // NimBLE gets entropy from the synchronized controller (HCI LE Rand).
    ble_addr_t candidate={};
    rc=ESP_ERR_INVALID_STATE;
    for(unsigned draw=0;draw<4;++draw){
      const int rng=ble_hs_id_gen_rnd(0,&candidate);
      if(rng){rc=rng;break;}
      if(!valid(candidate.val))continue;
      memcpy(identity,candidate.val,sizeof(identity));
      rc=nvs_set_blob(h,"runtime-v1",identity,sizeof(identity));
      if(rc==ESP_OK)rc=nvs_commit(h);
      break;
    }
  }else if(rc==ESP_OK && (len!=sizeof(identity)||!valid(identity))){
    rc=ESP_ERR_INVALID_STATE; // Preserve invalid or colliding metadata for diagnosis.
  }
  nvs_close(h);
  return rc;
}

static int configureRuntimeIdentity(ble_addr_t &address){
  ble_addr_t setup=setupOnAirAddress;
  if(!setupOnAirKnown){
    if(finalizedThisBoot)return ESP_ERR_INVALID_STATE; // The live handoff requires an observed Setup address.
    // Cold boot of a paired device does not bring up Setup. The unmodified
    // protocomm path uses the public controller identity on this ESP32-S3
    // when no custom/random identity has been installed.
    setup.type=BLE_ADDR_PUBLIC;
    const int rc=ble_hs_id_copy_addr(setup.type,setup.val,nullptr);
    if(rc)return rc;
  }
  static uint8_t saved[6]={};
  static bool loaded=false;
  if(!loaded){
    int rc=loadRuntimeIdentity(setup,saved);
    if(rc)return rc;
    loaded=true;
  }
  if(!memcmp(saved,setup.val,sizeof(saved)))return ESP_ERR_INVALID_STATE;
  int rc=ble_hs_id_set_rnd(saved);
  if(rc)return rc;
  address.type=BLE_OWN_ADDR_RANDOM;
  rc=ble_hs_id_copy_addr(BLE_ADDR_RANDOM,address.val,nullptr);
  if(rc)return rc;
  return memcmp(address.val,saved,sizeof(saved))==0?0:ESP_ERR_INVALID_STATE;
}
#endif

struct BleFragment {uint32_t generation;uint16_t size;uint8_t bytes[512];};
struct BleMessage {uint32_t generation=0,epoch=0,queuedAt=0,ticket=0;Traffic traffic=Traffic::Reliable;uint16_t size=0;uint8_t bytes[768]={};};
QueueHandle_t bleRx=nullptr,bleControlQueue=nullptr,bleUrgentQueue=nullptr,bleAudioQueue=nullptr;
uint16_t runtimeWriteHandle=0,runtimeControlHandle=0,runtimeAudioHandle=0;
std::atomic<bool> runtimeBleOn{false},runtimeConnected{false},runtimeFault{false},bleAudioInFlight{false};
std::atomic<uint32_t> bleGeneration{1};
std::atomic<uint16_t> runtimeConn{0},runtimeMtu{23};
std::atomic<bool> controlSubscribed{false},audioSubscribed{false};
uint32_t bleFrameId=0,bleDrops=0,bleSent=0,bleLastRxId=0,bleAssemblyAt=0,bleControlPendingAt=0;
BleMessage bleControlPending,bleAudioPending;
String bleLatestSnapshot;
uint32_t bleSnapshotAt=0,bleQueueHigh=0,bleOldest=0,bleFragments[4]={};
uint8_t bleUrgentRun=0;
enum class BleFault:uint8_t { None, RxOverflow, TxOverflow, NotReady, Encode, QueueAge, Fragment, Mtu, Notify, Subscription, HostReset };
std::atomic<BleFault> bleFault{BleFault::None};
std::atomic<int> bleStatus{0},bleDisconnectReason{0};
void markBleFault(BleFault reason,int status=0){
  BleFault expected=BleFault::None;
  if(bleFault.compare_exchange_strong(expected,reason))bleStatus=status;
  runtimeFault=true;
}
void discardBleSnapshot(){
  if(bleLatestSnapshot.length())++controlStats.drops;
  bleLatestSnapshot="";
}
void flushBleUnsentControl(){
  discardBleSnapshot();
  if(bleControlQueue)xQueueReset(bleControlQueue);
  if(bleUrgentQueue)xQueueReset(bleUrgentQueue);
}
uint16_t bleControlOffset=0,bleAudioOffset=0,bleControlCapacity=0,bleAudioCapacity=0;
uint8_t bleControlIndex=0,bleAudioIndex=0;
uint32_t bleControlId=0,bleAudioId=0;
struct BleAssembly {uint32_t id=0;uint16_t size=0,used=0;uint8_t count=0,index=0;uint8_t bytes[768]={};};
BleAssembly bleAssembly;
void revoke();
bool bleAudioAllowed(uint32_t generation,uint32_t epoch);
static uint32_t bleAudioNotifyDrops=0,bleAudioCanceled=0,bleAudioSentBytes=0;
void clearBleQueues(bool resetIds=false){
  if(bleRx)xQueueReset(bleRx);if(bleControlQueue)xQueueReset(bleControlQueue);if(bleAudioQueue)xQueueReset(bleAudioQueue);
  if(bleUrgentQueue)xQueueReset(bleUrgentQueue);
  discardBleSnapshot();
  bleUrgentRun=0;
  bleQueueHigh=bleOldest=0;
  bleAudioInFlight=false;
  if(bleAudioPending.size)++bleAudioCanceled;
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
bool sealBleControl(const String &packet,BleMessage &message){
  String sealed=bleSeal(packet);
  if(!sealed.length()||sealed.length()>768)return false;
  message.generation=bleGeneration.load();message.size=sealed.length();
  memcpy(message.bytes,sealed.c_str(),message.size);
  return true;
}
bool bleSendControl(const String &packet,Traffic kind,uint32_t ticket){
  if(!runtimeTransportReady()||!bleControlQueue){
    if(kind==Traffic::Snapshot)++controlStats.drops;
    else markBleFault(BleFault::NotReady);
    return false;
  }
  if(kind==Traffic::Snapshot){
    if(bleLatestSnapshot.length())++controlStats.replaced;
    bleLatestSnapshot=packet;bleSnapshotAt=millis();
    return true;
  }
  BleMessage message;
  if(!sealBleControl(packet,message)){markBleFault(BleFault::Encode);return false;}
  message.queuedAt=millis();message.traffic=kind;message.ticket=ticket;
  // Keep STATE and input on the same ordered lane. Grant ACK and reset may pass it.
  const bool urgent=packet.startsWith("X1|K|")||packet.indexOf("|RESET|")>=0;
  // Reserve four ordered slots for STATE and release even under edge pressure.
  if((!urgent&&kind==Traffic::Reliable&&uxQueueSpacesAvailable(bleControlQueue)<=4)||
      xQueueSend(urgent?bleUrgentQueue:bleControlQueue,&message,0)!=pdTRUE){
    markBleFault(BleFault::TxOverflow);
    return false;
  }
  bleQueueHigh=max(bleQueueHigh,uint32_t(uxQueueMessagesWaiting(bleControlQueue)+uxQueueMessagesWaiting(bleUrgentQueue)));
  return true;
}
enum class BleAudioEnqueue { Queued, Busy, Rejected };
BleAudioEnqueue bleQueueAudio(const uint8_t *packet,size_t size,uint32_t generation,uint32_t epoch){
  if(!bleAudioQueue||size!=P8::BLE_PACKET||!runtimeTransportReady()||!bleAudioAllowed(generation,epoch))
    return BleAudioEnqueue::Rejected;
  BleMessage message;message.generation=bleGeneration.load();message.epoch=epoch;message.size=size;message.traffic=Traffic::Audio;memcpy(message.bytes,packet,size);
  // One whole encrypted frame at most, including the message currently fragmenting.
  bool expected=false;
  if(!bleAudioInFlight.compare_exchange_strong(expected,true))return BleAudioEnqueue::Busy;
  if(xQueueSend(bleAudioQueue,&message,0)==pdTRUE)return BleAudioEnqueue::Queued;
  bleAudioInFlight=false;
  return BleAudioEnqueue::Rejected;
}
enum class RuntimeBleState { Off, Synchronizing, Running, Failed };
RuntimeBleState runtimeBleState=RuntimeBleState::Off;
static std::atomic<bool> connectionChanged{false};
static std::atomic<bool> hostSynced{false},hostExited{false},restartAdvertising{false};
static std::atomic<int> stopResult{INT_MIN};
static bool portOwned=false,hostStarted=false;
static uint32_t runtimeDue=0;
static uint8_t runtimeAttempts=0;
#if GPTW_BLE_DIAGNOSTICS
static uint32_t runtimeDatabaseGeneration=0;
#endif
#if GPTW_BLE_ISOLATED_IDENTITY
static std::atomic<int> runtimeIdentityFault{0};
#endif

static int runtimeAccess(uint16_t conn,uint16_t,ble_gatt_access_ctxt *ctx,void*){
  if(ctx->op!=BLE_GATT_ACCESS_OP_WRITE_CHR)return BLE_ATT_ERR_READ_NOT_PERMITTED;
  if(!runtimeConnected||conn!=runtimeConn.load())return BLE_ATT_ERR_WRITE_NOT_PERMITTED;
  BleFragment fragment;
  fragment.generation=bleGeneration.load();
  const int rc=ble_hs_mbuf_to_flat(ctx->om,fragment.bytes,sizeof(fragment.bytes),&fragment.size);
  if(rc||fragment.size<=12)return BLE_ATT_ERR_INVALID_ATTR_VALUE_LEN;
  if(!bleRx||xQueueSend(bleRx,&fragment,0)!=pdTRUE){
    markBleFault(BleFault::RxOverflow,BLE_ATT_ERR_INSUFFICIENT_RES);
    return BLE_ATT_ERR_INSUFFICIENT_RES;
  }
  return 0;
}

static ble_gatt_chr_def runtimeCharacteristics[]={
  {.uuid=&BLE_WRITE.u,.access_cb=runtimeAccess,.flags=BLE_GATT_CHR_F_WRITE,.val_handle=&runtimeWriteHandle},
  {.uuid=&BLE_CONTROL.u,.access_cb=runtimeAccess,.flags=BLE_GATT_CHR_F_NOTIFY,.val_handle=&runtimeControlHandle},
  {.uuid=&BLE_AUDIO.u,.access_cb=runtimeAccess,.flags=BLE_GATT_CHR_F_NOTIFY,.val_handle=&runtimeAudioHandle},
  {},
};
static const ble_gatt_svc_def runtimeServices[]={
  {.type=BLE_GATT_SVC_TYPE_PRIMARY,.uuid=&BLE_SERVICE.u,.characteristics=runtimeCharacteristics},
  {},
};

static int runtimeGap(ble_gap_event *event,void*){
  switch(event->type){
  case BLE_GAP_EVENT_CONNECT: {
    const auto conn=event->connect.conn_handle;
    Serial.printf("[BLE] connect status=%d\n",event->connect.status);
    if(event->connect.status){restartAdvertising=true;break;}
#if GPTW_BLE_ISOLATED_IDENTITY || GPTW_BLE_DIAGNOSTICS
    ble_gap_conn_desc desc={};
    const int find=ble_gap_conn_find(conn,&desc);
#if GPTW_BLE_DIAGNOSTICS
    if(!find)logBleAddress("runtime_connection_ota",desc.our_ota_addr);
    Serial.printf("[BLE-DIAG] runtime_connect db=%lu generation=%lu conn=%u address_rc=%d\n",
      (unsigned long)runtimeDatabaseGeneration,(unsigned long)(bleGeneration.load()+1),conn,find);
#endif
#if GPTW_BLE_ISOLATED_IDENTITY
    uint8_t configured[6]={};
    const int check=find?find:ble_hs_id_copy_addr(BLE_ADDR_RANDOM,configured,nullptr);
    if(check||desc.our_ota_addr.type!=BLE_ADDR_RANDOM||
        memcmp(desc.our_ota_addr.val,configured,sizeof(configured))){
      runtimeIdentityFault=check?check:ESP_ERR_INVALID_STATE;
      runtimeBleOn=false;
      ble_gap_terminate(conn,BLE_ERR_REM_USER_CONN_TERM);
      break;
    }
#endif
#endif
    if(runtimeConnected){ble_gap_terminate(conn,BLE_ERR_REM_USER_CONN_TERM);break;}
    runtimeConn=conn;
    runtimeMtu=ble_att_mtu(conn);
    controlSubscribed=false;
    audioSubscribed=false;
    ++bleGeneration;
    runtimeFault=false;
    bleFault=BleFault::None;
    connectionChanged=true;
    runtimeConnected=true;
    ble_gap_set_data_len(conn,251,2120);
    ble_gap_upd_params params={};
    params.itvl_min=6;params.itvl_max=12;params.supervision_timeout=400;
    ble_gap_update_params(conn,&params);
    break;
  }
  case BLE_GAP_EVENT_DISCONNECT:
    if(event->disconnect.conn.conn_handle!=runtimeConn.load())break;
    bleDisconnectReason=event->disconnect.reason;
    runtimeConnected=false;
    controlSubscribed=false;
    audioSubscribed=false;
    ++bleGeneration;
    connectionChanged=true;
    restartAdvertising=true;
    Serial.printf("[BLE] disconnected reason=%d\n",event->disconnect.reason);
#if GPTW_BLE_DIAGNOSTICS
    Serial.printf("[BLE-DIAG] runtime_disconnect ms=%lu db=%lu generation=%lu conn=%u reason=%d\n",
      (unsigned long)millis(),(unsigned long)runtimeDatabaseGeneration,(unsigned long)bleGeneration.load(),
      event->disconnect.conn.conn_handle,event->disconnect.reason);
#endif
    break;
  case BLE_GAP_EVENT_MTU:
    if(event->mtu.conn_handle==runtimeConn.load()){
      runtimeMtu=event->mtu.value;
      Serial.printf("[BLE] mtu=%u\n",event->mtu.value);
    }
    break;
  case BLE_GAP_EVENT_SUBSCRIBE:
    if(!runtimeConnected||event->subscribe.conn_handle!=runtimeConn.load())break;
    if(event->subscribe.attr_handle==runtimeControlHandle){
      controlSubscribed=event->subscribe.cur_notify;
      Serial.printf("[BLE] control_subscribe=%u\n",event->subscribe.cur_notify);
    }else if(event->subscribe.attr_handle==runtimeAudioHandle){
      audioSubscribed=event->subscribe.cur_notify;
      Serial.printf("[BLE] audio_subscribe=%u\n",event->subscribe.cur_notify);
    }else break;
#if GPTW_BLE_DIAGNOSTICS
    Serial.printf("[BLE-DIAG] runtime_subscribe ms=%lu db=%lu generation=%lu handle=%u notify=%u reason=%u\n",
      (unsigned long)millis(),(unsigned long)runtimeDatabaseGeneration,(unsigned long)bleGeneration.load(),
      event->subscribe.attr_handle,event->subscribe.cur_notify,event->subscribe.reason);
#endif
    if(!event->subscribe.cur_notify)markBleFault(BleFault::Subscription);
    break;
  }
  return 0;
}

static int advertiseRuntime(){
  ble_addr_t address={};
#if GPTW_BLE_ISOLATED_IDENTITY
  int rc=configureRuntimeIdentity(address);
  if(rc){runtimeIdentityFault=rc;return rc;}
#else
  int rc=ble_hs_util_ensure_addr(0);
  if(!rc)rc=ble_hs_id_infer_auto(0,&address.type);
  if(rc)return rc;
#if GPTW_BLE_DIAGNOSTICS
  const int read=ble_hs_id_copy_addr(address.type,address.val,nullptr);
  if(read)Serial.printf("[BLE-DIAG] runtime_identity_read rc=%d\n",read);
#endif
#endif
  ble_hs_adv_fields primary={};
  primary.flags=BLE_HS_ADV_F_DISC_GEN|BLE_HS_ADV_F_BREDR_UNSUP;
  primary.uuids128=&BLE_SERVICE;
  primary.num_uuids128=1;
  primary.uuids128_is_complete=1;
  if((rc=ble_gap_adv_set_fields(&primary)))return rc;
  const String name="GPTW_BLE_"+device.substring(6);
  if((rc=ble_svc_gap_device_name_set(name.c_str())))return rc;
  ble_hs_adv_fields response={};
  response.name=(const uint8_t*)name.c_str();
  response.name_len=name.length();
  response.name_is_complete=1;
  if((rc=ble_gap_adv_rsp_set_fields(&response)))return rc;
  ble_gap_adv_params params={};
  params.conn_mode=BLE_GAP_CONN_MODE_UND;
  params.disc_mode=BLE_GAP_DISC_MODE_GEN;
  rc=ble_gap_adv_start(address.type,nullptr,BLE_HS_FOREVER,&params,runtimeGap,nullptr);
#if GPTW_BLE_DIAGNOSTICS
  if(!rc)logBleAddress("runtime_advertising_identity",address);
  Serial.printf("[BLE-DIAG] runtime_advertising db=%lu isolated=%d rc=%d\n",
    (unsigned long)runtimeDatabaseGeneration,GPTW_BLE_ISOLATED_IDENTITY,rc);
#endif
  return rc;
}

static void runtimeHostTask(void*){
  nimble_port_run();
  hostExited=true;
  vTaskDelete(nullptr);
}

static void runtimeStopTask(void*){
  int rc=nimble_port_stop();
  if(!rc){
    const uint32_t started=millis();
    while(!hostExited&&millis()-started<500)delay(1);
    rc=hostExited?nimble_port_deinit():ESP_ERR_TIMEOUT;
  }
  stopResult=rc;
  vTaskDelete(nullptr);
}

// Called after disabling runtime input and outside the provisioning Guard.
bool stopRuntimeBle(){
  runtimeBleOn=false;
  runtimeConnected=false;
  controlSubscribed=false;
  audioSubscribed=false;
  ++bleGeneration;
  clearBleQueues(true);
  if(!portOwned)return esp_bt_controller_get_status()==ESP_BT_CONTROLLER_STATUS_IDLE;
  int rc=0;
  if(hostStarted){
    stopResult=INT_MIN;
    if(xTaskCreate(runtimeStopTask,"ble-stop",4096,nullptr,5,nullptr)!=pdPASS)rc=ESP_ERR_NO_MEM;
    else {
      const uint32_t started=millis();
      while(stopResult.load()==INT_MIN&&millis()-started<2000)delay(1);
      rc=stopResult.load();
      if(rc==INT_MIN)rc=ESP_ERR_TIMEOUT;
    }
  }else rc=nimble_port_deinit();
  const auto controller=esp_bt_controller_get_status();
  Serial.printf("[BLE] stop result=%d controller=%d\n",rc,controller);
  if(rc||controller!=ESP_BT_CONTROLLER_STATUS_IDLE){
    runtimeBleState=RuntimeBleState::Failed;
    fatal=true;
    error("HostError","ble_runtime","stop_failed");
    return false;
  }
  portOwned=false;hostStarted=false;hostSynced=false;restartAdvertising=false;connectionChanged=false;
  runtimeBleState=RuntimeBleState::Off;
  return true;
}

static void runtimeStartFailed(const char *reason,int result){
  Serial.printf("[BLE] %s result=%d attempt=%u\n",reason,result,runtimeAttempts);
  if(!stopRuntimeBle()||runtimeAttempts>=4){
    runtimeBleState=RuntimeBleState::Failed;
    fatal=true;
    error("HostError","ble_runtime",reason);
  }else runtimeDue=millis()+250*runtimeAttempts;
}

// Cold boot, handoff and wake enter through the same nonblocking sync wait.
void serviceRuntimeLifecycle(){
  if(fatal||bleOn||sleepPreparing||record.state!=PAIRED||record.transport!=RuntimeTransport::Ble)return;
#if GPTW_BLE_ISOLATED_IDENTITY
  if(const int identityError=runtimeIdentityFault.load()){
    Serial.printf("[BLE] runtime_identity_failed rc=%d\n",identityError);
    stopRuntimeBle();
    runtimeBleState=RuntimeBleState::Failed;
    fatal=true;
    error("HostError","ble_runtime","runtime_identity_failed");
    return;
  }
#endif
  if(runtimeBleState==RuntimeBleState::Off){
    if((int32_t)(millis()-runtimeDue)<0)return;
    ++runtimeAttempts;
    if(!bleRx)bleRx=xQueueCreate(32,sizeof(BleFragment));
    if(!bleControlQueue)bleControlQueue=xQueueCreate(16,sizeof(BleMessage));
    if(!bleUrgentQueue)bleUrgentQueue=xQueueCreate(8,sizeof(BleMessage));
    if(!bleAudioQueue)bleAudioQueue=xQueueCreate(1,sizeof(BleMessage));
    if(!bleRx||!bleControlQueue||!bleUrgentQueue||!bleAudioQueue){runtimeStartFailed("queues",ESP_ERR_NO_MEM);return;}
    clearBleQueues(true);
    runtimeFault=false;
    const auto controller=esp_bt_controller_get_status();
    if(controller!=ESP_BT_CONTROLLER_STATUS_IDLE){runtimeStartFailed("controller_busy",controller);return;}
#if GPTW_BLE_DIAGNOSTICS
    ++runtimeDatabaseGeneration;
#endif
    const int init=nimble_port_init();
    Serial.printf("[BLE] init result=%d controller=%d\n",init,esp_bt_controller_get_status());
    if(init){runtimeStartFailed("init_failed",init);return;}
    portOwned=true;
    hostSynced=false;hostExited=false;
    runtimeWriteHandle=runtimeControlHandle=runtimeAudioHandle=0;
    ble_hs_cfg.sync_cb=[](){hostSynced=true;};
    ble_hs_cfg.reset_cb=[](int reason){
      hostSynced=false;runtimeBleOn=false;runtimeConnected=false;
      ++bleGeneration;markBleFault(BleFault::HostReset,reason);restartAdvertising=true;
      Serial.printf("[BLE] host_reset reason=%d\n",reason);
    };
    // Runtime authentication is the existing signed P6/X1 exchange. Keep
    // the same NimBLE security-manager settings as the Arduino runtime.
    ble_hs_cfg.sm_io_cap=BLE_HS_IO_NO_INPUT_OUTPUT;
    ble_hs_cfg.sm_bonding=0;
    ble_hs_cfg.sm_mitm=0;
    ble_hs_cfg.sm_sc=1;
    ble_hs_cfg.sm_our_key_dist=BLE_SM_PAIR_KEY_DIST_ENC;
    ble_hs_cfg.sm_their_key_dist=BLE_SM_PAIR_KEY_DIST_ENC;
    ble_store_config_init();
    ble_svc_gap_init();
    ble_svc_gatt_init();
    int rc=ble_att_set_preferred_mtu(512);
    if(!rc)rc=ble_gatts_count_cfg(runtimeServices);
    if(!rc)rc=ble_gatts_add_svcs(runtimeServices);
    Serial.printf("[BLE] service registration result=%d\n",rc);
    if(rc){runtimeStartFailed("service_registration",rc);return;}
    hostStarted=xTaskCreate(runtimeHostTask,"ble-host",6144,nullptr,configMAX_PRIORITIES-4,nullptr)==pdPASS;
    if(!hostStarted){runtimeStartFailed("host_task",ESP_ERR_NO_MEM);return;}
    runtimeDue=millis()+2500;
    runtimeBleState=RuntimeBleState::Synchronizing;
    return;
  }
  if(runtimeBleState==RuntimeBleState::Running){
    if(!restartAdvertising.exchange(false))return;
    runtimeBleState=RuntimeBleState::Synchronizing;
    runtimeDue=millis()+2500;
  }
  if(runtimeBleState!=RuntimeBleState::Synchronizing)return;
  if(!hostSynced){
    if((int32_t)(millis()-runtimeDue)>=0)runtimeStartFailed("host_sync_timeout",ESP_ERR_TIMEOUT);
    return;
  }
  if(!runtimeWriteHandle||!runtimeControlHandle||!runtimeAudioHandle){
    runtimeStartFailed("service_handles_missing",ESP_ERR_INVALID_STATE);return;
  }
  if(!runtimeBleOn&&runtimeFault.exchange(false)){
    revoke();
    clearBleQueues(true);
  }
#if GPTW_BLE_DIAGNOSTICS
  static uint32_t loggedGeneration=0;
  if(loggedGeneration!=runtimeDatabaseGeneration){
    loggedGeneration=runtimeDatabaseGeneration;
    uint16_t serviceHandle=0;
    const int gatt=ble_gatts_find_svc(&BLE_SERVICE.u,&serviceHandle);
    Serial.printf("[BLE-DIAG] runtime_db generation=%lu attempt=%u service_rc=%d service=%u write=%u control=%u audio=%u\n",
      (unsigned long)runtimeDatabaseGeneration,runtimeAttempts,gatt,serviceHandle,runtimeWriteHandle,runtimeControlHandle,runtimeAudioHandle);
  }
#endif
  const int rc=ble_gap_adv_active()||runtimeConnected?0:advertiseRuntime();
#if GPTW_BLE_ISOLATED_IDENTITY
  if(runtimeIdentityFault.load())return; // Retire on the next lifecycle tick.
#endif
  Serial.printf("[BLE] host_synced=1 service_ready=1 advertising_result=%d\n",rc);
  if(rc||(!ble_gap_adv_active()&&!runtimeConnected)){
    runtimeStartFailed("advertising",rc?rc:ESP_ERR_INVALID_STATE);
    return;
  }
  runtimeBleOn=true;
  runtimeBleState=RuntimeBleState::Running;
  runtimeAttempts=0;
}
bool bleReadControl(String &packet){
  BleFragment fragment;
  for(int budget=0;budget<32&&xQueueReceive(bleRx,&fragment,0)==pdTRUE;++budget){
    if(fragment.generation!=bleGeneration.load())continue;
    const uint8_t *b=fragment.bytes;uint32_t id=((uint32_t)b[4]<<24)|((uint32_t)b[5]<<16)|((uint32_t)b[6]<<8)|b[7];
    uint16_t total=((uint16_t)b[10]<<8)|b[11],part=fragment.size-12;uint8_t index=b[8],count=b[9];
    if(b[0]!='B'||b[1]!='T'||b[2]!=1||b[3]!=1||!count||count>128||index>=count||!total||total>768||count>total||id<=bleLastRxId){++bleDrops;continue;}
    if(bleAssembly.id&&millis()-bleAssemblyAt>=200){markBleFault(BleFault::Fragment);return false;}
    if(!bleAssembly.id){if(index!=0){bleLastRxId=id;++bleDrops;continue;}bleAssembly.id=id;bleAssembly.size=total;bleAssembly.count=count;bleAssemblyAt=millis();}
    if(bleAssembly.id!=id||bleAssembly.size!=total||bleAssembly.count!=count||bleAssembly.index!=index||bleAssembly.used+part>total){bleLastRxId=max(id,bleAssembly.id);bleAssembly={};++bleDrops;continue;}
    memcpy(bleAssembly.bytes+bleAssembly.used,b+12,part);bleAssembly.used+=part;++bleAssembly.index;
    if(bleAssembly.index==count){bool complete=bleAssembly.used==total;String sealed((const char*)bleAssembly.bytes,bleAssembly.used);bleLastRxId=id;bleAssembly={};
      if(complete&&bleOpen(sealed,packet))return true;++bleDrops;
    }
  }return false;
}
bool takeBleControl(BleMessage &message){
  if(bleUrgentRun<3&&xQueueReceive(bleUrgentQueue,&message,0)==pdTRUE){++bleUrgentRun;return true;}
  if(xQueueReceive(bleControlQueue,&message,0)==pdTRUE){bleUrgentRun=0;return true;}
  if(xQueueReceive(bleUrgentQueue,&message,0)==pdTRUE)return true;
  if(!bleLatestSnapshot.length())return false;
  const uint32_t now=millis();
  const bool ready=now-bleSnapshotAt<100&&sealBleControl(bleLatestSnapshot,message);
  bleLatestSnapshot="";
  if(!ready){++controlStats.drops;return false;}
  message.traffic=Traffic::Snapshot;
  message.queuedAt=bleSnapshotAt;message.ticket=0;
  return true;
}
void serviceRuntimeBle(){
  if(!runtimeBleOn)return;
  if(runtimeFault.exchange(false)){
    const auto fault=bleFault.exchange(BleFault::None);
    const char *reasons[]={"ble_runtime_fault","ble_rx_overflow","ble_tx_overflow","ble_not_ready",
      "ble_control_encode","ble_queue_deadline","ble_fragment_deadline","ble_mtu_changed","ble_notify_failed","ble_unsubscribed","ble_host_reset"};
    runtimeFailure(reasons[(int)fault],bleStatus.load());
    if(runtimeConnected)ble_gap_terminate(runtimeConn.load(),BLE_ERR_REM_USER_CONN_TERM);
    return;
  }
  if(connectionChanged.exchange(false)){
    const int reason=bleDisconnectReason.exchange(0);
    if(reason&&(authenticated||hn.length()))runtimeFailure("ble_disconnected",reason);
    else revoke();
    clearBleQueues(true);
    lastBeacon=0;
  }
  if(!runtimeTransportReady())return;
  if(bleAssembly.id&&millis()-bleAssemblyAt>=200){markBleFault(BleFault::Fragment);return;}
  // Switch lanes only between control messages. The decoder supports control/audio interleaving.
  for(int budget=0;budget<32;++budget){
    if(!bleControlPending.size&&takeBleControl(bleControlPending)){
      bleControlOffset=bleControlIndex=0;
      bleControlId=++bleFrameId;
      bleControlPendingAt=millis();
      const uint32_t age=bleControlPendingAt-bleControlPending.queuedAt;
      bleOldest=max(bleOldest,age);
      if(age>=400){markBleFault(BleFault::QueueAge);return;}
      bleControlCapacity=min((uint16_t)255,(uint16_t)(max((uint16_t)23,runtimeMtu.load())-15));
    }
    bool control=bleControlPending.size;
    if(!control&&!bleAudioPending.size&&xQueueReceive(bleAudioQueue,&bleAudioPending,0)==pdTRUE){
      bleAudioOffset=bleAudioIndex=0;bleAudioId=++bleFrameId;
      bleAudioCapacity=min((uint16_t)255,(uint16_t)(max((uint16_t)23,runtimeMtu.load())-15));
    }
    BleMessage &message=control?bleControlPending:bleAudioPending;
    if(!message.size)return;
    if(!bleFrameId){markBleFault(BleFault::Fragment);return;}
    const bool optional=message.traffic==Traffic::Snapshot;
    if(control&&millis()-bleControlPendingAt>=200){
      if(optional){message.size=0;++controlStats.drops;continue;}
      markBleFault(BleFault::Fragment);return;
    }
    uint16_t &offset=control?bleControlOffset:bleAudioOffset;uint8_t &index=control?bleControlIndex:bleAudioIndex;
    uint32_t id=control?bleControlId:bleAudioId;
    if(message.generation!=bleGeneration.load()||(!control&&!bleAudioAllowed(0,message.epoch))){
      message.size=0;offset=0;if(!control){bleAudioInFlight=false;++bleAudioCanceled;}++bleDrops;continue;
    }
    uint16_t capacity=control?bleControlCapacity:bleAudioCapacity;
    if(capacity+15>runtimeMtu.load()){
      if(!control)++bleAudioCanceled;
      if(control&&!optional)markBleFault(BleFault::Mtu);
      else {message.size=0;if(!control)bleAudioInFlight=false;++bleDrops;}
      return;
    }
    uint16_t length=min(capacity,(uint16_t)(message.size-offset));uint8_t frame[267]={'B','T',1,(uint8_t)(control?1:2)};
    frame[4]=id>>24;frame[5]=id>>16;frame[6]=id>>8;frame[7]=id;frame[8]=index;frame[9]=(message.size+capacity-1)/capacity;frame[10]=message.size>>8;frame[11]=message.size;
    memcpy(frame+12,message.bytes+offset,length);
    os_mbuf *buffer=ble_hs_mbuf_from_flat(frame,length+12);
    const int result=buffer?ble_gatts_notify_custom(runtimeConn.load(),control?runtimeControlHandle:runtimeAudioHandle,buffer):BLE_HS_ENOMEM;
    if(result!=0){
      if(!control)++bleAudioNotifyDrops;
      // Retry buffer pressure within the current message deadline; NimBLE owns the mbuf.
      if(control&&(result==BLE_HS_ENOMEM||result==BLE_HS_EBUSY))return;
      if(control||result==BLE_HS_ENOTCONN)markBleFault(BleFault::Notify,result);
      else {message.size=0;if(!control)bleAudioInFlight=false;++bleDrops;}
      return;
    }
    ++bleFragments[(int)message.traffic];
    ++index;offset+=length;
    if(offset==message.size){
      if(!control)bleAudioSentBytes+=message.size;
      message.size=0;offset=0;++bleSent;
      ++controlStats.tx[(int)message.traffic];
      if(control){
        const uint32_t now=millis();
        controlStats.sendMax=max(controlStats.sendMax,uint32_t(now-message.queuedAt));
        controlSent(message.ticket,now);
      }else bleAudioInFlight=false;
    }
  }
}
void logBleAudioTx(uint32_t now,const char *phase){
  const uint32_t frames=controlStats.tx[(int)Traffic::Audio];
  const uint32_t fragments=bleFragments[(int)Traffic::Audio];
  if(frames||fragments||bleAudioNotifyDrops||bleAudioCanceled){
    Serial.printf("[BLE-AUDIO-TX] phase=%s ms=%u elapsed_ms=%u generation=%u frames=%u bytes=%u fragments=%u notify_failures=%u canceled=%u mtu=%u\n",
      phase,now,uint32_t(now-controlStats.at),bleGeneration.load(),frames,bleAudioSentBytes,
      fragments,bleAudioNotifyDrops,bleAudioCanceled,runtimeMtu.load());
  }
  bleAudioNotifyDrops=bleAudioCanceled=bleAudioSentBytes=bleFragments[(int)Traffic::Audio]=0;
}
void logRuntimeStats(uint32_t now){
  unsigned depth=0;
  if(record.transport==RuntimeTransport::Ble&&bleControlQueue&&bleUrgentQueue)
    depth=uxQueueMessagesWaiting(bleControlQueue)+uxQueueMessagesWaiting(bleUrgentQueue);
  Serial.printf("[SESSION] stats mode=%s transport=%s elapsed_ms=%u tx=%u/%u/%u/%u rx=%u/%u/%u/%u replaced=%u drops=%u retries=%u depth=%u high=%u oldest_ms=%u send_max_ms=%u ack_max_ms=%u mtu=%u fragments=%u/%u/%u/%u ack_age_ms=%u grant_age_ms=%u\n",
    optimizedHost?"optimized":"legacy",record.transport==RuntimeTransport::Ble?"ble":"wifi",uint32_t(now-controlStats.at),
    controlStats.tx[0],controlStats.tx[1],controlStats.tx[2],controlStats.tx[3],
    controlStats.rx[0],controlStats.rx[1],controlStats.rx[2],controlStats.rx[3],
    controlStats.replaced,controlStats.drops+bleDrops,controlStats.retries,depth,bleQueueHigh,bleOldest,
    controlStats.sendMax,controlStats.ackMax,record.transport==RuntimeTransport::Ble?runtimeMtu.load():0,
    bleFragments[0],bleFragments[1],bleFragments[2],bleFragments[3],uint32_t(now-lastAck),uint32_t(now-lastG));
  if(record.transport==RuntimeTransport::Ble)logBleAudioTx(now,"window");
  bleQueueHigh=depth;bleOldest=0;bleDrops=0;
  for(auto &count:bleFragments)count=0;
}
