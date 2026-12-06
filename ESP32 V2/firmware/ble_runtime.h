#pragma once
// BTF/1 runtime uses the Arduino core's ESP32-S3 NimBLE stack, only after WiFiProv deinit.
#include <esp_bt.h>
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
struct BleFragment {uint32_t generation;uint16_t size;uint8_t bytes[512];};
struct BleMessage {uint32_t generation=0,epoch=0;uint16_t size=0;uint8_t bytes[768]={};};
QueueHandle_t bleRx=nullptr,bleControlQueue=nullptr,bleAudioQueue=nullptr;
uint16_t runtimeWriteHandle=0,runtimeControlHandle=0,runtimeAudioHandle=0;
std::atomic<bool> runtimeBleOn{false},runtimeConnected{false},runtimeFault{false},bleAudioInFlight{false};
std::atomic<uint32_t> bleGeneration{1};
std::atomic<uint16_t> runtimeConn{0},runtimeMtu{23};
std::atomic<bool> controlSubscribed{false},audioSubscribed{false};
uint32_t bleFrameId=0,bleDrops=0,bleSent=0,bleLastRxId=0,bleAssemblyAt=0,bleControlPendingAt=0;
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
enum class RuntimeBleState { Off, Synchronizing, Running, Failed };
RuntimeBleState runtimeBleState=RuntimeBleState::Off;
static std::atomic<bool> connectionChanged{false};
static std::atomic<bool> hostSynced{false},hostExited{false},restartAdvertising{false};
static std::atomic<int> stopResult{INT_MIN};
static bool portOwned=false,hostStarted=false;
static uint32_t runtimeDue=0;
static uint8_t runtimeAttempts=0;

static int runtimeAccess(uint16_t conn,uint16_t,ble_gatt_access_ctxt *ctx,void*){
  if(ctx->op!=BLE_GATT_ACCESS_OP_WRITE_CHR)return BLE_ATT_ERR_READ_NOT_PERMITTED;
  if(!runtimeConnected||conn!=runtimeConn.load())return BLE_ATT_ERR_WRITE_NOT_PERMITTED;
  BleFragment fragment;
  fragment.generation=bleGeneration.load();
  const int rc=ble_hs_mbuf_to_flat(ctx->om,fragment.bytes,sizeof(fragment.bytes),&fragment.size);
  if(rc||fragment.size<=12)return BLE_ATT_ERR_INVALID_ATTR_VALUE_LEN;
  if(!bleRx||xQueueSend(bleRx,&fragment,0)!=pdTRUE){
    runtimeFault=true;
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
    if(runtimeConnected){ble_gap_terminate(conn,BLE_ERR_REM_USER_CONN_TERM);break;}
    runtimeConn=conn;
    runtimeMtu=ble_att_mtu(conn);
    controlSubscribed=false;
    audioSubscribed=false;
    ++bleGeneration;
    runtimeFault=false;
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
    runtimeConnected=false;
    controlSubscribed=false;
    audioSubscribed=false;
    ++bleGeneration;
    connectionChanged=true;
    restartAdvertising=true;
    Serial.printf("[BLE] disconnected reason=%d\n",event->disconnect.reason);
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
    if(!event->subscribe.cur_notify)runtimeFault=true;
    break;
  }
  return 0;
}

static int advertiseRuntime(){
  uint8_t addressType=0;
  int rc=ble_hs_util_ensure_addr(0);
  if(!rc)rc=ble_hs_id_infer_auto(0,&addressType);
  if(rc)return rc;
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
  return ble_gap_adv_start(addressType,nullptr,BLE_HS_FOREVER,&params,runtimeGap,nullptr);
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
  if(runtimeBleState==RuntimeBleState::Off){
    if((int32_t)(millis()-runtimeDue)<0)return;
    ++runtimeAttempts;
    if(!bleRx)bleRx=xQueueCreate(32,sizeof(BleFragment));
    if(!bleControlQueue)bleControlQueue=xQueueCreate(16,sizeof(BleMessage));
    if(!bleAudioQueue)bleAudioQueue=xQueueCreate(1,sizeof(BleMessage));
    if(!bleRx||!bleControlQueue||!bleAudioQueue){runtimeStartFailed("queues",ESP_ERR_NO_MEM);return;}
    clearBleQueues(true);
    runtimeFault=false;
    const auto controller=esp_bt_controller_get_status();
    if(controller!=ESP_BT_CONTROLLER_STATUS_IDLE){runtimeStartFailed("controller_busy",controller);return;}
    const int init=nimble_port_init();
    Serial.printf("[BLE] init result=%d controller=%d\n",init,esp_bt_controller_get_status());
    if(init){runtimeStartFailed("init_failed",init);return;}
    portOwned=true;
    hostSynced=false;hostExited=false;
    runtimeWriteHandle=runtimeControlHandle=runtimeAudioHandle=0;
    ble_hs_cfg.sync_cb=[](){hostSynced=true;};
    ble_hs_cfg.reset_cb=[](int reason){
      hostSynced=false;runtimeBleOn=false;runtimeConnected=false;
      ++bleGeneration;runtimeFault=true;restartAdvertising=true;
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
  const int rc=ble_gap_adv_active()||runtimeConnected?0:advertiseRuntime();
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
  if(!runtimeBleOn)return;
  if(connectionChanged.exchange(false)){
    revoke();
    clearBleQueues(true);
    lastBeacon=0;
  }
  if(runtimeFault.exchange(false)){
    revoke();
    if(runtimeConnected)ble_gap_terminate(runtimeConn.load(),BLE_ERR_REM_USER_CONN_TERM);
    return;
  }
  if(!runtimeTransportReady())return;
  // Control always preempts audio, even between fragments. Never wait for GATT in this loop.
  for(int budget=0;budget<32;++budget){
    if(!bleControlPending.size&&xQueueReceive(bleControlQueue,&bleControlPending,0)==pdTRUE){
      bleControlOffset=bleControlIndex=0;
      bleControlId=++bleFrameId;
      bleControlPendingAt=millis();
      bleControlCapacity=min((uint16_t)255,(uint16_t)(max((uint16_t)23,runtimeMtu.load())-15));
    }
    bool control=bleControlPending.size;
    if(!control&&!bleAudioPending.size&&xQueueReceive(bleAudioQueue,&bleAudioPending,0)==pdTRUE){bleAudioOffset=bleAudioIndex=0;bleAudioId=++bleFrameId;bleAudioCapacity=min((uint16_t)255,(uint16_t)(max((uint16_t)23,runtimeMtu.load())-15));}
    BleMessage &message=control?bleControlPending:bleAudioPending;
    if(!message.size)return;
    if(!bleFrameId||(control&&millis()-bleControlPendingAt>=200)){
      Serial.println("[BLE] control_fragment_deadline");
      runtimeFault=true;
      return;
    }
    uint16_t &offset=control?bleControlOffset:bleAudioOffset;uint8_t &index=control?bleControlIndex:bleAudioIndex;
    uint32_t id=control?bleControlId:bleAudioId;
    if(message.generation!=bleGeneration.load()||(!control&&!bleAudioAllowed(0,message.epoch))){message.size=0;offset=0;if(!control)bleAudioInFlight=false;++bleDrops;continue;}
    uint16_t capacity=control?bleControlCapacity:bleAudioCapacity;
    if(capacity+15>runtimeMtu.load()){if(control)runtimeFault=true;else{message.size=0;bleAudioInFlight=false;++bleDrops;}return;}
    uint16_t length=min(capacity,(uint16_t)(message.size-offset));uint8_t frame[267]={'B','T',1,(uint8_t)(control?1:2)};
    frame[4]=id>>24;frame[5]=id>>16;frame[6]=id>>8;frame[7]=id;frame[8]=index;frame[9]=(message.size+capacity-1)/capacity;frame[10]=message.size>>8;frame[11]=message.size;
    memcpy(frame+12,message.bytes+offset,length);
    os_mbuf *buffer=ble_hs_mbuf_from_flat(frame,length+12);
    const int result=buffer?ble_gatts_notify_custom(runtimeConn.load(),control?runtimeControlHandle:runtimeAudioHandle,buffer):BLE_HS_ENOMEM;
    if(result!=0){
      // NimBLE consumes the mbuf even on failure. Control overflow closes the session;
      // audio pressure discards this frame rather than accumulating latency.
      if(control&&(result==BLE_HS_ENOMEM||result==BLE_HS_EBUSY))return;
      if(control){Serial.printf("[BLE] control_notify_failed=%d\n",result);runtimeFault=true;}
      else {message.size=0;bleAudioInFlight=false;++bleDrops;}
      return;
    }
    ++index;offset+=length;if(offset==message.size){message.size=0;offset=0;if(!control)bleAudioInFlight=false;++bleSent;}
  }
}
