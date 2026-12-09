// XIAO ESP32S3 Sense, Arduino ESP32 3.3.12. Authenticated X1 / P8AU firmware.
#include <Arduino.h>
#include <atomic>
#if !ARDUINO_USB_CDC_ON_BOOT || !ARDUINO_USB_MODE
#error "Build with USBMode=hwcdc,CDCOnBoot=default so Serial uses the USB COM port."
#endif
#include <WiFi.h>
#include <WiFiUdp.h>
#include <WiFiProv.h>
#include <driver/gpio.h>
#include <network_provisioning/manager.h>
#include <protocomm_ble.h>
#include <esp_wifi.h>
#include <esp_system.h>
#include <esp_mac.h>
#include <nvs.h>
#include <cJSON.h>
#include <mbedtls/md.h>

static const char POP[]="24681357"; // Accepted personal-use shared PoP, not device identity.
static constexpr gpio_num_t PTT=GPIO_NUM_1, SUBMIT=GPIO_NUM_2, SWITCH_TAB=GPIO_NUM_4, LED=GPIO_NUM_21;
static constexpr char FIRMWARE_VERSION[]="0.9.1";
static constexpr gpio_num_t BUTTON_PINS[]={PTT,SUBMIT,SWITCH_TAB};
enum SavedState:uint32_t { EMPTY=0, PREPARED=1, WAIT_FINAL=2, PAIRED=3, QUARANTINED=4 };
enum class RuntimeTransport:uint32_t {Wifi=0,Ble=1};
struct LegacyPairRecord {uint32_t schema; SavedState state; uint8_t key[32];char tx[33];wifi_config_t wifi;};
struct PairHeader {uint32_t schema;SavedState state;uint8_t key[32];char tx[33];RuntimeTransport transport;};
struct PairRecord {uint32_t schema; SavedState state; uint8_t key[32];char tx[33];wifi_config_t wifi;RuntimeTransport transport;};
PairRecord record={};
SemaphoreHandle_t mutex;
struct Guard {
  bool locked;
  explicit Guard(TickType_t wait=portMAX_DELAY):locked(mutex&&xSemaphoreTakeRecursive(mutex,wait)==pdTRUE){}
  ~Guard(){if(locked)xSemaphoreGiveRecursive(mutex);}
  Guard(const Guard&)=delete;Guard& operator=(const Guard&)=delete;
};
WiFiUDP udp;
String device, dn, hn, finalDn, finalHn, stage="search";
IPAddress hostIP;
uint16_t hostPort=3335;
uint32_t ownerSession=0,identifyAt=0,startedAt=0,lastBeacon=0,lastOnline=0,lastState=0,seq=0,lastAck=0,lastG=0,hseq=0,comboAt=0,rebootAt=0,lastWifiRetry=0,retryMs=5000;
bool identified=false,sawReleased=false,sawPressed=false,authenticated=false,versionOK=false,bleOn=true,udpOn=false,finalizedThisBoot=false,fatal=false;
bool rawPtt=false,rawSubmit=false,ptt=false,submit=false,comboLatched=false;
uint32_t hostRetryAt=0,hostRetryMs=5000;
bool switchTabPressed=false;
#include "tab_buttons.h"
RawButtons rawButtons;
ButtonDebounce pttDebounce, submitDebounce, switchDebounce;
bool rawHost=false, optimizedHost=false;
uint8_t optimizedOffers=0;
uint32_t resetRequestedAt=0;
bool resetRequested=false,resetAcknowledged=false;
struct NetEvent {int id;int reason;};
QueueHandle_t wifiEvents;
std::atomic<bool> wifiEventOverflow{false}, ignoreStaEvents{false};
std::atomic<bool> provisioningEnded{false};
std::atomic<uint32_t> disconnectedSetupSession{UINT32_MAX};
enum class SetupHandoff { Idle, ReplyPending, Stopping };
SetupHandoff setupHandoff=SetupHandoff::Idle;
uint32_t handoffDeadline=0;
bool sleepPreparing=false,runtimeInputInhibited=false,pairedStaNeedsConfig=false;
struct Event {uint32_t id;String code,stage,reason;};
Event events[16];uint32_t eventId=0;size_t eventCount=0;bool eventsOverflow=false;String lastErrorCode;

String hexBytes(const uint8_t *b,size_t n){static const char h[]="0123456789abcdef";String s;s.reserve(n*2);for(size_t i=0;i<n;i++){s+=h[b[i]>>4];s+=h[b[i]&15];}return s;}
String randomHex(size_t n){uint8_t b[32];esp_fill_random(b,n);String s=hexBytes(b,n);memset(b,0,sizeof(b));return s;}
bool hexString(const String &s,size_t n){if(s.length()!=n)return false;for(char c:s)if(!((c>='0'&&c<='9')||(c>='a'&&c<='f')))return false;return true;}
String sign(const String &base){uint8_t tag[32];mbedtls_md_context_t ctx;mbedtls_md_init(&ctx);const auto *info=mbedtls_md_info_from_type(MBEDTLS_MD_SHA256);if(mbedtls_md_setup(&ctx,info,1)!=0){mbedtls_md_free(&ctx);return "";}mbedtls_md_hmac_starts(&ctx,record.key,32);mbedtls_md_hmac_update(&ctx,(const uint8_t*)base.c_str(),base.length());mbedtls_md_hmac_finish(&ctx,tag);mbedtls_md_free(&ctx);return base+"|"+hexBytes(tag,32);}
bool valid(const String &base,const String &tag){if(!hexString(tag,64))return false;String expected=sign(base);String t=expected.substring(expected.length()-64);uint8_t diff=0;for(int i=0;i<64;i++)diff|=tag[i]^t[i];return diff==0;}
void revoke();
bool runtimeTransportReady();
enum class Traffic:uint8_t { Reliable, Deadline, Snapshot, Audio };
struct ControlStats {
  uint32_t tx[4]={},rx[4]={},drops=0,replaced=0,retries=0,ackMax=0,sendMax=0,at=0;
};
ControlStats controlStats;
bool faultReported=false;
void runtimeFailure(const char *reason,int status=0);
void controlSent(uint32_t ticket,uint32_t now);
bool bleSendControl(const String &packet,Traffic kind,uint32_t ticket);
void send(const String &packet,IPAddress ip,uint16_t port,Traffic kind=Traffic::Reliable,uint32_t ticket=0){
  if(packet.isEmpty()){
    if(kind==Traffic::Snapshot)++controlStats.drops;
    else runtimeFailure("control_sign");
    return;
  }
  if(record.transport==RuntimeTransport::Ble){bleSendControl(packet,kind,ticket);return;}
  if(!udp.beginPacket(ip,port)||udp.print(packet)!=packet.length()||!udp.endPacket()){
    if(kind==Traffic::Snapshot)++controlStats.drops;
    else runtimeFailure("udp_send");
    return;
  }
  ++controlStats.tx[(int)kind];
  controlSent(ticket,millis());
}
void error(const char *code,const char *where,const char *reason){
  stage="error";lastErrorCode=code;if(eventCount==16){eventsOverflow=true;for(size_t i=1;i<16;i++)events[i-1]=events[i];eventCount=15;}
  events[eventCount++]={++eventId,String(code),String(where),String(reason)};
  Serial.printf("[ERROR] %s/%s/%s\n",code,where,reason);
}
bool saveRecord(SavedState state){
  PairRecord next=record;next.schema=2;next.state=state;
  if(next.transport==RuntimeTransport::Wifi&&esp_wifi_get_config(WIFI_IF_STA,&next.wifi)!=ESP_OK)return false;
  if(next.transport==RuntimeTransport::Ble)memset(&next.wifi,0,sizeof(next.wifi));
  PairHeader header={};header.schema=2;header.state=state;memcpy(header.key,next.key,32);memcpy(header.tx,next.tx,33);header.transport=next.transport;
  uint8_t blob[sizeof(PairHeader)+sizeof(wifi_config_t)]={};memcpy(blob,&header,sizeof(header));
  size_t length=sizeof(header);if(next.transport==RuntimeTransport::Wifi){memcpy(blob+length,&next.wifi,sizeof(next.wifi));length+=sizeof(next.wifi);}
  nvs_handle_t h;if(nvs_open("gptw-x1",NVS_READWRITE,&h)!=ESP_OK){memset(blob,0,sizeof(blob));return false;}
  esp_err_t e=nvs_set_blob(h,"pair",blob,length);if(e==ESP_OK)e=nvs_commit(h);nvs_close(h);memset(blob,0,sizeof(blob));
  if(e!=ESP_OK)return false;record=next;return true;
}
bool loadRecord(){
  nvs_handle_t h;if(nvs_open("gptw-x1",NVS_READWRITE,&h)!=ESP_OK)return false;
  size_t size=0;esp_err_t e=nvs_get_blob(h,"pair",nullptr,&size);
  if(e==ESP_ERR_NVS_NOT_FOUND){nvs_close(h);return true;}
  uint8_t blob[max(sizeof(LegacyPairRecord),sizeof(PairHeader)+sizeof(wifi_config_t))]={};
  if(e!=ESP_OK||size>sizeof(blob)||size<4){nvs_close(h);return false;}
  e=nvs_get_blob(h,"pair",blob,&size);nvs_close(h);bool valid=false;uint32_t schema=0;memcpy(&schema,blob,4);
  if(e==ESP_OK&&schema==1&&size==sizeof(LegacyPairRecord)){
    LegacyPairRecord legacy;memcpy(&legacy,blob,sizeof(legacy));record.schema=1;record.state=legacy.state;memcpy(record.key,legacy.key,32);memcpy(record.tx,legacy.tx,33);record.wifi=legacy.wifi;record.transport=RuntimeTransport::Wifi;memset(&legacy,0,sizeof(legacy));valid=true;
  }else if(e==ESP_OK&&schema==2&&size>=sizeof(PairHeader)){
    PairHeader header;memcpy(&header,blob,sizeof(header));
    valid=(header.transport==RuntimeTransport::Wifi&&size==sizeof(header)+sizeof(wifi_config_t))||(header.transport==RuntimeTransport::Ble&&size==sizeof(header));
    if(valid){record.schema=2;record.state=header.state;memcpy(record.key,header.key,32);memcpy(record.tx,header.tx,33);record.transport=header.transport;if(record.transport==RuntimeTransport::Wifi)memcpy(&record.wifi,blob+sizeof(header),sizeof(record.wifi));}
    memset(&header,0,sizeof(header));
  }
  memset(blob,0,sizeof(blob));
  uint8_t any=0;for(uint8_t b:record.key)any|=b;
  return valid&&record.state>=PREPARED&&record.state<=QUARANTINED&&record.tx[32]==0&&hexString(record.tx,32)&&any;
}
bool resetMarker(bool set){nvs_handle_t h;if(nvs_open("gptw-reset",NVS_READWRITE,&h)!=ESP_OK)return false;esp_err_t e=set?nvs_set_u8(h,"pending",1):nvs_erase_key(h,"pending");if(!set&&e==ESP_ERR_NVS_NOT_FOUND)e=ESP_OK;if(e==ESP_OK)e=nvs_commit(h);nvs_close(h);return e==ESP_OK;}
bool cleanReset(){
  // RESETTING is in a separate namespace and is removed only after every clear succeeds.
  nvs_handle_t h;if(nvs_open("gptw-x1",NVS_READWRITE,&h)!=ESP_OK)return false;
  esp_err_t e=nvs_erase_all(h);if(e==ESP_OK)e=nvs_commit(h);nvs_close(h);if(e!=ESP_OK)return false;
  if(WiFi.getMode()==WIFI_OFF&&!WiFi.mode(WIFI_STA))return false;
  if(esp_wifi_restore()!=ESP_OK)return false;
  memset(&record,0,sizeof(record));return resetMarker(false);
}
void revoke();
void publishAudio();
#include "ble_runtime.h"
#include "controls.h"
#include "audio_session.h"
void revoke(){
  const bool bleRuntime=record.transport==RuntimeTransport::Ble;
  const bool hadSession=authenticated||hn.length();
  if(bleRuntime){
    clearBleQueues();
    logBleAudioTx(millis(),"session_end");
  }
  rawHost=optimizedHost=false;
  optimizedOffers=0;
  controlStats={};
  faultReported=false;
  closeRuntime();
  authenticated=false;
  versionOK=false;
  hn="";
  dn=randomHex(8);
  seq=hseq=lastAck=lastG=lastState=0;
  if(hadSession){
    hostRetryAt=millis()+(bleRuntime?250:hostRetryMs);
    if(!bleRuntime)hostRetryMs=min((uint32_t)30000,hostRetryMs+5000);
  }
  publishAudio();
}
void runtimeFailure(const char *reason,int status){
  if(!faultReported){
    faultReported=true;
    const uint32_t now=millis();
    Serial.printf("[SESSION] first_fault=%s status=%d mode=%s seq=%u ack_age_ms=%u grant_age_ms=%u retries=%u drops=%u high=%u oldest_ms=%u mtu=%u\n",
      reason,status,optimizedHost?"optimized":"legacy",seq,uint32_t(now-lastAck),
      uint32_t(now-lastG),controlStats.retries,controlStats.drops+bleDrops,bleQueueHigh,bleOldest,runtimeMtu.load());
  }
  revoke();
}
void physicalReset(){
  resetRequested=resetAcknowledged=false;
  revoke();stage="resetting";
  if(!resetMarker(true)||!cleanReset()){fatal=true;error("HostError","reset","persist_failed");return;}
  rebootAt=millis()+500;
}
void onEvent(arduino_event_t *e){
  NetEvent event={0,0};
  if(e->event_id==ARDUINO_EVENT_WIFI_STA_GOT_IP)event.id=1;
  if(e->event_id==ARDUINO_EVENT_WIFI_STA_DISCONNECTED){event.reason=e->event_info.wifi_sta_disconnected.reason;event.id=2;}
  if(e->event_id==ARDUINO_EVENT_PROV_CRED_RECV)event.id=3;
  // WiFiGeneric has completed manager deinit before forwarding this event.
  if(e->event_id==ARDUINO_EVENT_PROV_END)provisioningEnded=true;
  if((event.id==1||event.id==2)&&ignoreStaEvents.load())return;
  if(event.id&&wifiEvents&&xQueueSend(wifiEvents,&event,0)!=pdTRUE)wifiEventOverflow=true;
}
void onSetupDisconnect(void*,esp_event_base_t,int32_t,void *data){
  const auto *event=static_cast<const protocomm_ble_event_t*>(data);
  disconnectedSetupSession=event->conn_handle;
#if GPTW_BLE_DIAGNOSTICS
  Serial.printf("[BLE-DIAG] setup_disconnect ms=%lu conn=%u reason=%u\n",
    (unsigned long)millis(),event->conn_handle,event->disconnect_reason);
#endif
}
const char *text(cJSON *o,const char *name){const cJSON *v=cJSON_GetObjectItemCaseSensitive(o,name);return cJSON_IsString(v)?v->valuestring:nullptr;}
bool only(cJSON *o,const char *allowed){for(cJSON *i=o?o->child:nullptr;i;i=i->next){String needle=String("|")+i->string+"|";if(!strstr(allowed,needle.c_str()))return false;}return true;}
bool nonceArgs(cJSON *a){const char *d=text(a,"deviceNonce"),*h=text(a,"hostNonce");return only(a,"|deviceNonce||hostNonce|")&&d&&h&&dn==d&&hn==h&&authenticated&&versionOK&&(record.transport==RuntimeTransport::Ble||WiFi.status()==WL_CONNECTED);}
const char *phase(){if(record.state==PAIRED)return finalizedThisBoot?"FINALIZED":"PAIRED";if(record.state==WAIT_FINAL)return "WAIT_FINAL";if(record.state==PREPARED)return "PREPARED";return "CANDIDATE";}
esp_err_t setupEndpoint(uint32_t session,const uint8_t *in,ssize_t len,uint8_t **out,ssize_t *outLen,void*){
  Serial.println("[SETUP] enter");
  Guard guard(pdMS_TO_TICKS(1500));
  if(!guard.locked){Serial.println("[SETUP] lock_timeout");return ESP_ERR_TIMEOUT;}
#if GPTW_BLE_ISOLATED_IDENTITY || GPTW_BLE_DIAGNOSTICS
  const bool wasKnown=setupOnAirKnown;
  if(session<=UINT16_MAX)observeSetupConnection(uint16_t(session));
#if GPTW_BLE_DIAGNOSTICS
  if(!wasKnown&&setupOnAirKnown){
    logBleAddress("setup_connection_ota",setupOnAirAddress);
    Serial.printf("[BLE-DIAG] setup_connect conn=%lu status=0\n",(unsigned long)session);
  }
#else
  (void)wasKnown;
#endif
#endif
  Serial.println("[SETUP] lock_acquired");
  if(!in||len<=0||len>2048){Serial.println("[SETUP] invalid_bounds");return ESP_ERR_INVALID_ARG;}
  cJSON *q=cJSON_ParseWithLength((const char*)in,len);if(!q){Serial.println("[SETUP] invalid_json");return ESP_ERR_INVALID_ARG;}
  cJSON *id=cJSON_GetObjectItemCaseSensitive(q,"id"),*v=cJSON_GetObjectItemCaseSensitive(q,"v"),*a=cJSON_GetObjectItemCaseSensitive(q,"args");
  const char *op=text(q,"op"),*tx=text(q,"tx");
  if(!only(q,"|v||id||op||tx||args|")||!cJSON_IsNumber(v)||v->valuedouble!=1||!cJSON_IsNumber(id)||id->valuedouble<1||id->valuedouble>0xfffffffe||id->valuedouble!=(uint32_t)id->valuedouble||!op||!cJSON_IsObject(a)){Serial.println("[SETUP] invalid_envelope");cJSON_Delete(q);return ESP_ERR_INVALID_ARG;}
  Serial.println("[SETUP] envelope_valid");
  if(strcmp(op,"HELLO")==0)Serial.println("[SETUP] command_HELLO");
  else if(strcmp(op,"IDENTIFY")==0)Serial.println("[SETUP] command_IDENTIFY");
  else if(strcmp(op,"STATUS")==0)Serial.println("[SETUP] command_STATUS");
  cJSON *r=cJSON_CreateObject(),*data=cJSON_CreateObject();String result="REJECTED";
  bool matchTx=record.tx[0]?tx&&String(tx)==record.tx:(!tx);
  if(!fatal&&String(op)=="HELLO"&&only(a,"")){
    // HELLO never enrolls an already paired device or grants runtime permission.
    result="OK";cJSON_AddNumberToObject(data,"appProtocol",1);cJSON_AddStringToObject(data,"audio","P8AU/1");cJSON_AddStringToObject(data,"device",device.c_str());cJSON_AddStringToObject(data,"firmwareVersion",FIRMWARE_VERSION);
    cJSON *caps=cJSON_AddArrayToObject(data,"capabilities");for(const char *c:{"identify1","commit1","combo1","gate1","switchTab1","buttonEdges1","bleRuntime1"})cJSON_AddItemToArray(caps,cJSON_CreateString(c));
  }else if(!fatal&&matchTx&&String(op)=="IDENTIFY"&&only(a,"")&&record.state==EMPTY){
    ownerSession=session;identified=false;sawReleased=false;sawPressed=false;identifyAt=millis();stage="identify";result="OK";
  }else if(!fatal&&String(op)=="STATUS"&&only(a,"")&&matchTx){result="OK";
  }else if(!fatal&&bleOn&&matchTx&&session==ownerSession&&record.state==EMPTY&&record.tx[0]&&stage=="error"&&lastErrorCode=="E08"&&String(op)=="WIFI_RETRY"&&only(a,"")&&WiFi.status()!=WL_CONNECTED){
    // Only an uncommitted provisioning session can replace failed credentials.
    revoke();
    if(network_prov_mgr_reset_wifi_sm_state_on_failure()==ESP_OK){stage="wifi";lastErrorCode="";eventCount=0;eventsOverflow=false;result="OK";}
  }else if(!fatal&&matchTx&&session==ownerSession&&String(op)=="BEGIN"&&only(a,"")&&identified&&record.state==EMPTY&&record.tx[0]==0){
    String t=randomHex(16);strlcpy(record.tx,t.c_str(),sizeof(record.tx));esp_fill_random(record.key,32);startedAt=millis();revoke();result="OK";cJSON_AddStringToObject(data,"key",hexBytes(record.key,32).c_str());
  }else if(!fatal&&bleOn&&matchTx&&session==ownerSession&&record.state==EMPTY&&record.tx[0]&&String(op)=="SELECT_BLE"&&only(a,"|version||hostNonce|")&&cJSON_GetNumberValue(cJSON_GetObjectItem(a,"version"))==1&&text(a,"hostNonce")&&hexString(text(a,"hostNonce"),16)){
    revoke();record.transport=RuntimeTransport::Ble;hn=text(a,"hostNonce");stage="authenticating";
    String context=device+"|"+String(record.tx)+"|ble|1|"+dn+"|"+hn;
    cJSON_AddStringToObject(data,"deviceNonce",dn.c_str());cJSON_AddStringToObject(data,"proof",sign("BTSET1|D|"+context).c_str());result="OK";
  }else if(!fatal&&bleOn&&matchTx&&session==ownerSession&&record.state==EMPTY&&record.transport==RuntimeTransport::Ble&&String(op)=="BLE_PROOF"&&only(a,"|deviceNonce||hostNonce||proof|")&&text(a,"deviceNonce")&&text(a,"hostNonce")&&dn==text(a,"deviceNonce")&&hn==text(a,"hostNonce")&&text(a,"proof")){
    String context=device+"|"+String(record.tx)+"|ble|1|"+dn+"|"+hn,expected=sign("BTSET1|H|"+context),proof=text(a,"proof");uint8_t diff=expected.length()==proof.length()?0:1;
    if(!diff)for(size_t i=0;i<proof.length();i++)diff|=expected[i]^proof[i];
    if(!diff){authenticated=true;versionOK=true;result="OK";cJSON_AddStringToObject(data,"proof",sign("BTSET1|A|"+context).c_str());}
  }else if(!fatal&&matchTx&&session==ownerSession&&record.state==EMPTY&&record.transport==RuntimeTransport::Wifi&&String(op)=="HOST_CONFIG"&&only(a,"|controlPort||audioPort|")&&cJSON_GetNumberValue(cJSON_GetObjectItem(a,"controlPort"))==3335&&cJSON_GetNumberValue(cJSON_GetObjectItem(a,"audioPort"))==3333){
    if(WiFi.status()==WL_CONNECTED){revoke();startedAt=millis();stage="discovering";}
    result="OK";
  }else if(!fatal&&matchTx&&session==ownerSession&&record.tx[0]&&nonceArgs(a)){
    if(String(op)=="PREPARE"&&record.state==EMPTY&&saveRecord(PREPARED)){stage="preparing";result="DEVICE_PREPARED";}
    else if(String(op)=="COMMIT"&&record.state==PREPARED&&saveRecord(WAIT_FINAL)){stage="committing";result="DEVICE_SAVED";}
    else if(String(op)=="FINALIZE"&&record.state==WAIT_FINAL&&saveRecord(PAIRED)){
      finalizedThisBoot=true;
      finalDn=dn;
      finalHn=hn;
      stage=record.transport==RuntimeTransport::Ble?"waiting_runtime":"waiting_wifi_only";
      disconnectedSetupSession=UINT32_MAX;
      setupHandoff=SetupHandoff::ReplyPending;
      // The desktop reads the response before closing its setup link. If the
      // reply or disconnect is lost, allow signed runtime recovery in this boot.
      handoffDeadline=millis()+(record.transport==RuntimeTransport::Ble?2500:1200);
      Serial.println("[SETUP] finalize_persisted");
      result="FINALIZED";
    }
  }else if(!fatal&&matchTx&&String(op)=="CANCEL"&&only(a,"")){
    // Commit/cancel races quarantine persistently before restarting in BLE mode.
    revoke();if(resetMarker(true)){result="CANCELED";rebootAt=millis()+1200;stage="canceled";}else{fatal=true;}
  }
  cJSON_AddBoolToObject(data,"eventsOverflow",eventsOverflow);eventsOverflow=false;
  cJSON_AddNumberToObject(r,"v",1);cJSON_AddNumberToObject(r,"id",id->valuedouble);
  if(record.tx[0])cJSON_AddStringToObject(r,"tx",record.tx);else cJSON_AddNullToObject(r,"tx");
  cJSON_AddStringToObject(r,"stage",stage.c_str());cJSON_AddStringToObject(r,"result",result.c_str());cJSON_AddItemToObject(r,"data",data);
  cJSON *es=cJSON_AddArrayToObject(r,"events");for(size_t i=0;i<eventCount;i++){cJSON *e=cJSON_CreateObject();cJSON_AddNumberToObject(e,"eventId",events[i].id);cJSON_AddStringToObject(e,"code",events[i].code.c_str());cJSON_AddStringToObject(e,"stage",events[i].stage.c_str());cJSON_AddStringToObject(e,"reason",events[i].reason.c_str());cJSON_AddItemToArray(es,e);}
  eventCount=0;char *encoded=cJSON_PrintUnformatted(r);cJSON_Delete(q);cJSON_Delete(r);if(!encoded){Serial.println("[SETUP] response_alloc_failed");return ESP_ERR_NO_MEM;}
  *outLen=strlen(encoded);*out=(uint8_t*)encoded;Serial.println("[SETUP] response_ready");return ESP_OK;
}
void updateButtons(uint32_t now,uint8_t buttonMask){
  bool p=buttonMask&1,s=buttonMask&2,w=buttonMask&4;
  switchTabPressed=switchDebounce.sample(now,w);
  bool oldP=ptt;
  rawPtt=p;rawSubmit=s;
  if(!p||s){
    permitted=false;
    if(captureRequested){captureRequested=false;publishAudio();}
  }
  // Raw chord closes worker gate before debounce and independently of Host.
  if(p&&s){
    permitted=false;
    if(!comboAt)comboAt=now;
    comboLatched=true;
    if(now-comboAt>=5000){
      permitted=captureRequested=false;
      controlMode="RESETTING";suppressSend=true;publishAudio();
      if(optimizedHost&&runtimeTransportReady()){
        resetRequested=true;resetRequestedAt=now;
        clearControls();flushBleUnsentControl();
        controlEvent("RESET");
      }else{
        controlEvent("RESET");physicalReset();
      }
      comboAt=0;return;
    }
  }else comboAt=0;
  ptt=pttDebounce.sample(now,p);submit=submitDebounce.sample(now,s);
  p=ptt;s=submit;
  if(stage=="identify"){
    if(now-identifyAt>=30000){identified=false;error("E07","identify","timeout");}
    else if(!p&&!s&&!sawPressed)sawReleased=true;
    else if(sawReleased&&p&&!s&&!comboLatched)sawPressed=true;
    if(sawPressed&&!p&&!s&&!comboLatched){identified=true;stage="wifi";}
  }
  const bool active=authenticated&&versionOK&&record.state==PAIRED&&!bleOn&&(record.transport!=RuntimeTransport::Ble||grantReceived);
  if(active){
    if(p&&s&&controlMode!="COMBO"&&controlMode!="FINISH_NO_SEND"){
      controlMode="COMBO";suppressSend=true;submitArmed=false;controlEvent("COMBO_BEGIN");
    }else if(controlMode=="COMBO"&&!p){
      controlMode="FINISH_NO_SEND";permitted=false;runtimeArmed=false;submitArmed=false;controlEvent("COMBO_END");
    }else if(controlMode=="COMBO"&&p&&!s){
      controlMode=pressSeq?"TALK":"IDLE";permitted=false;controlEvent(pressSeq?"COMBO_RESUME":"STATE");
    }else if(!p&&oldP&&controlMode=="TALK"){
      controlMode=suppressSend?"FINISH_NO_SEND":"IDLE";permitted=false;controlEvent("UP");
    }else if(p&&!oldP&&!s&&runtimeArmed){
      if(dictationReady&&now-lastG<1200){controlMode="TALK";controlEvent("DOWN");}
      else runtimeArmed=false;
    }
    if(!p&&!s){runtimeArmed=true;submitArmed=true;}
  }
  if(!p&&!s)comboLatched=false;
  const bool ready=!fatal&&!rebootAt&&active&&runtimeTransportReady()&&rawHost;
  if(ready){
    // Bit 3 reports safety inhibition, including raw PTT before debounce.
    const bool inhibited=rawPtt||comboLatched||controlMode=="RESETTING"||
      !submitReady||!grantReceived||now-lastG>=1200;
    uint8_t mask=(ptt?1:0)|(submit?2:0)|(switchTabPressed?4:0)|(inhibited?8:0);
    rawButtons.sample(now,mask,optimizedHost,[](bool edge,bool baseline,uint32_t water,uint32_t time,uint8_t state){
      if(!edge&&!baseline&&optimizedHost&&baselinePending)return;
      const char *type=edge?"BUTTON_EDGE:":!optimizedHost?"BUTTON_STATE:":baseline?"BUTTON_BASELINE:":"BUTTON_SAMPLE:";
      String action=String(type)+String(water)+":"+String(time)+":"+String(state);
      controlEvent(action.c_str());
    });
  }

}

bool startPairedStation(){
  // Reapply the validated pairing record after the driver is restarted.
  if(WiFi.getMode()==WIFI_OFF)WiFi.setSleep(WIFI_PS_NONE);
  if(!WiFi.mode(WIFI_STA))return false;
  if(!WiFi.setSleep(WIFI_PS_NONE))return false;
  if(esp_wifi_set_config(WIFI_IF_STA,&record.wifi)!=ESP_OK)return false;
  pairedStaNeedsConfig=false;
  return esp_wifi_connect()==ESP_OK;
}

void updateWifi(){
  if(record.transport==RuntimeTransport::Ble)return;
  if(wifiEventOverflow.exchange(false))error("HostError","wifi_events","overflow");
  NetEvent event={0,0};
  for(int budget=0;budget<16&&xQueueReceive(wifiEvents,&event,0)==pdTRUE;budget++){
  int e=event.id;
  if(e==3){startedAt=millis();stage="connecting";}
  if(e==1&&WiFi.status()==WL_CONNECTED){startedAt=millis();lastAck=0;retryMs=5000;if(record.state!=PAIRED)stage="discovering";}
  if(e==2){runtimeFailure("wifi_disconnected",event.reason);if(bleOn&&record.tx[0])error("E08","wifi_auth",event.reason==WIFI_REASON_AUTH_FAIL?"incorrect_password":"ap_unavailable");}
  }
  if(WiFi.status()!=WL_CONNECTED){
    if(record.state==PAIRED&&millis()-lastWifiRetry>=retryMs){
      lastWifiRetry=millis();
      if(pairedStaNeedsConfig){
        if(!startPairedStation())Serial.println("[POWER] STA start retry failed");
      }else WiFi.reconnect();
      retryMs=min((uint32_t)30000,retryMs+5000);
    }
    if(bleOn&&stage=="connecting"&&millis()-startedAt>30000)error("E08","dhcp","timeout");return;
  }
  if(!udpOn)udpOn=udp.begin(3334);
  if(record.tx[0]&&!authenticated&&stage=="discovering"&&millis()-startedAt>20000)error("E09","host_discovery","host_not_found");
  if(record.tx[0]&&stage=="authenticating"&&millis()-startedAt>12000){error("E12","host_auth","timeout");revoke();}
}
void updateNetwork(){
  if(!runtimeTransportReady()||!record.tx[0]||fatal)return;
  uint32_t now=millis();
  if(authenticated&&now-lastAck>=2000){runtimeFailure("heartbeat_timeout");startedAt=now;}
  if(!authenticated&&hn.length()&&now-startedAt>12000){revoke();startedAt=now;}
  if(!authenticated&&(!hostRetryAt||(int32_t)(now-hostRetryAt)>=0)&&now-lastBeacon>=1200){lastBeacon=now;IPAddress broadcast;if(record.transport==RuntimeTransport::Wifi)broadcast=~(uint32_t)WiFi.subnetMask()|(uint32_t)WiFi.localIP();send("P6|B|"+device+"|"+dn,broadcast,3335);}
  for(int budget=0;budget<16;budget++){
    int n=0;IPAddress ip;uint16_t port=0;char b[513];String packet;
    if(record.transport==RuntimeTransport::Ble){if(!bleReadControl(packet))break;n=packet.length();if(n>512)continue;memcpy(b,packet.c_str(),n+1);}
    else {n=udp.parsePacket();if(!n)break;ip=udp.remoteIP();port=udp.remotePort();int read=udp.read(b,512);if(n>512||read!=n||port!=3335)continue;b[n]=0;packet=String(b);}
    String f[16];int count=0,start=0;for(int i=0;i<=n;i++)if(i==n||b[i]=='|'){if(count>=16){count=0;break;}f[count++]=packet.substring(start,i);start=i+1;}
    if(count<6||f[2]!=device||f[3]!=dn)continue;int cut=packet.lastIndexOf('|');if(!valid(packet.substring(0,cut),f[count-1])){if(bleOn)error("E12","host_auth","proof_failed");continue;}
    if(f[0]=="P6"&&f[1]=="H"&&count==6&&hexString(f[4],16)&&!authenticated){
      if(hn.length()&&(hn!=f[4]||(record.transport==RuntimeTransport::Wifi&&ip!=hostIP)))continue;hostIP=ip;hostPort=port;hn=f[4];stage=record.state==PAIRED?"reconnecting":"authenticating";startedAt=now;send(sign("P6|P|"+device+"|"+dn+"|"+hn),hostIP,hostPort);continue;
    }
    if((record.transport==RuntimeTransport::Wifi&&ip!=hostIP)||f[4]!=hn)continue;
    if(f[0]=="P6"&&f[1]=="A"&&count==6&&!authenticated){authenticated=true;lastAck=now;controlStats.at=now;hostRetryMs=5000;hostRetryAt=0;if(!bleOn&&record.transport==RuntimeTransport::Ble)Serial.println("[BLE] runtime_authenticated");}
    if(!authenticated)continue;
    if(f[0]=="X1"&&f[1]=="R"&&count==12&&f[5]==record.tx&&f[6]=="1"&&f[7]=="1"&&f[8]==(record.transport==RuntimeTransport::Wifi?"3335":"ble1")&&f[9]==(record.transport==RuntimeTransport::Wifi?"3333":"runtime")&&f[10]==phase()){if(!versionOK&&!bleOn&&record.transport==RuntimeTransport::Ble)Serial.println("[BLE] runtime_version_verified");versionOK=true;}
    ++controlStats.rx[(int)(f[0]=="X1"&&(f[1]=="A"||f[1]=="G")?Traffic::Deadline:Traffic::Reliable)];
    if(f[0]=="X1"&&f[1]=="U"&&count==7&&versionOK&&!rawHost){
      if(optimizedOffers&&optimizedOffers<=3&&f[5]=="buttonEdges2"){
        rawHost=optimizedHost=true;
        Serial.println("[SESSION] mode=optimized");
      }else if(optimizedOffers==4&&f[5]=="buttonEdges1"){
        rawHost=true;
        Serial.println("[SESSION] mode=legacy");
      }
    }
    if(f[0]=="X1"&&f[1]=="A"&&count==15){controlAck(packet.substring(0,cut),millis());}
    if(f[0]=="X1"&&f[1]=="G"&&count==13&&versionOK){
      if(!resetRequested)controlPermission(f,packet,cut,millis());
    }
  }
  if(!authenticated)return;
  if(!optimizedHost&&!resetRequested&&now-lastOnline>=400){
    lastOnline=now;
    send(sign("P6|O|"+device+"|"+dn+"|"+hn+"|"+(bleOn?"B":record.transport==RuntimeTransport::Ble?"L":"W")),hostIP,hostPort);
    if(!authenticated||!runtimeTransportReady())return;
    send(sign("X1|V|"+device+"|"+dn+"|"+hn+"|"+record.tx+(record.transport==RuntimeTransport::Wifi?"|1|1|3335|3333|":"|1|1|ble1|runtime|")+phase()),hostIP,hostPort);
    if(!authenticated||!runtimeTransportReady())return;
    if(versionOK&&!rawHost){
      // Optimized offers are sent only in paired runtime, after an accepted grant.
      // Old peers get buttonEdges1 after three unanswered offers.
      if(record.state==PAIRED&&!bleOn&&grantReceived){
        if(optimizedOffers<4)++optimizedOffers;
        const char *capability=optimizedOffers<=3?"buttonEdges2":"buttonEdges1";
        send(sign("X1|T|"+device+"|"+dn+"|"+hn+"|"+capability),hostIP,hostPort);
      }
    }
    if(record.transport==RuntimeTransport::Ble&&finalizedThisBoot&&versionOK)
      send(sign("X1|F|"+device+"|"+dn+"|"+hn+"|"+String(record.tx)+"|"+finalDn+"|"+finalHn),hostIP,hostPort);
  }
  if(!versionOK)return;
  now=millis();
  controlTick(now);
  if(authenticated&&now-controlStats.at>=10000){
    static uint32_t lastAudioSent=0;
    uint32_t audioSent;
    portENTER_CRITICAL(&audioMux);audioSent=audioMetrics.sent;portEXIT_CRITICAL(&audioMux);
    if(record.transport==RuntimeTransport::Wifi)controlStats.tx[(int)Traffic::Audio]=audioSent-lastAudioSent;
    lastAudioSent=audioSent;
    logRuntimeStats(now);
    if(record.transport==RuntimeTransport::Ble)reportBleCapture(true);
    controlStats={};controlStats.at=now;
  }
}
#include "power_saving.h"
void setup(){
  Serial.begin(115200);
  // USB logging is best effort: an unopened/full host CDC reader must never
  // stall control heartbeats or raw-button cancellation. Drop on backpressure.
  Serial.setTxTimeoutMs(0);
  configureButtonInputs();pinMode(LED,OUTPUT);digitalWrite(LED,HIGH);
  mutex=xSemaphoreCreateRecursiveMutex();wifiEvents=xQueueCreate(16,sizeof(NetEvent));if(!mutex||!wifiEvents){fatal=true;return;}
  WiFi.onEvent(onEvent);WiFi.mode(WIFI_STA);WiFi.setSleep(false);
  nvs_handle_t h;uint8_t resetting=0;esp_err_t e=nvs_open("gptw-reset",NVS_READWRITE,&h);if(e!=ESP_OK){fatal=true;return;}e=nvs_get_u8(h,"pending",&resetting);nvs_close(h);if(e!=ESP_OK&&e!=ESP_ERR_NVS_NOT_FOUND){fatal=true;return;}
  if(resetting&&!cleanReset()){fatal=true;return;}
  if(!loadRecord()){fatal=true;return;}
  // Read the stable STA address without depending on Arduino netif startup.
  uint8_t staMac[6]={};esp_err_t macResult=esp_read_mac(staMac,ESP_MAC_WIFI_STA);
  uint8_t anyByte=0;for(uint8_t b:staMac)anyByte|=b;
  if(macResult!=ESP_OK||!anyByte||(staMac[0]&1)){fatal=true;error("HostError","boot","invalid_sta_mac");return;}
  device=hexBytes(staMac,sizeof(staMac));device.toUpperCase();revoke();
  if(record.state==PAIRED&&record.tx[32]==0&&hexString(record.tx,32)){
    bleOn=false;stage="reconnecting";pairedStaNeedsConfig=true;
    if(record.transport==RuntimeTransport::Ble){
      pairedStaNeedsConfig=false;ignoreStaEvents=true;WiFi.setAutoReconnect(false);if(!WiFi.mode(WIFI_OFF)){fatal=true;error("HostError","ble_runtime","sta_off_failed");}
    }else if(!startPairedStation())Serial.println("[WIFI] paired STA start failed; will retry");
  }else{
    if(!resetMarker(true)||!cleanReset()){fatal=true;return;}
    WiFiProv.initProvision(NETWORK_PROV_SCHEME_BLE,NETWORK_PROV_SCHEME_HANDLER_NONE,false);
    if(network_prov_mgr_endpoint_create("gptw-setup")!=ESP_OK||!WiFiProv.disableAutoStop(1200)){fatal=true;return;}
    if(esp_event_handler_register(PROTOCOMM_TRANSPORT_BLE_EVENT,PROTOCOMM_TRANSPORT_BLE_DISCONNECTED,onSetupDisconnect,nullptr)!=ESP_OK){fatal=true;return;}
    String name="PROV_GPT_"+device.substring(6);
    WiFiProv.beginProvision(NETWORK_PROV_SCHEME_BLE,NETWORK_PROV_SCHEME_HANDLER_NONE,NETWORK_PROV_SECURITY_1,POP,name.c_str(),nullptr,nullptr,false);
    if(network_prov_mgr_endpoint_register("gptw-setup",setupEndpoint,nullptr)!=ESP_OK){fatal=true;return;}
    bleOn=true;stage="search";
    Serial.printf("[BLE] %s\n",name.c_str());
  }
  startAudio();
  lastButtonActivity=millis();
#if GPTW_BLE_DIAGNOSTICS
  Serial.printf("[BLE-DIAG] build firmware=%s sdk=%s isolated=%d\n",FIRMWARE_VERSION,ESP.getSdkVersion(),GPTW_BLE_ISOLATED_IDENTITY);
#endif
  Serial.printf("[BOOT] GPTW %s %s (%s)\n",FIRMWARE_VERSION,device.c_str(),bleOn?"SETUP_BLE":record.transport==RuntimeTransport::Ble?"BLE_RUNTIME":"WIFI_ONLY");
}
void loop(){
  if(!mutex){delay(1000);return;}
  bool stopProvision=false,setupStopped=false,staOff=false,reboot=false,lit=false;
  {
    Guard guard;
    const uint32_t sampledAt=millis();
    const uint8_t buttonMask=readButtonMask();
    if(!sleepPreparing){
#if GPTW_BLE_DIAGNOSTICS
      if(bleOn&&setupHandoff!=SetupHandoff::Stopping)logSetupDatabase();
#endif
      updatePowerInput(sampledAt,buttonMask);
      if(!resetRequested&&(!runtimeInputInhibited||armAfterWake(sampledAt,buttonMask)))updateButtons(sampledAt,buttonMask);
      if(!fatal){serviceRuntimeBle();updateWifi();updateNetwork();serviceRuntimeBle();}
      if(resetRequested){
        if(resetAcknowledged||!authenticated||millis()-resetRequestedAt>=1200)physicalReset();
      }else updatePowerIdle(millis());
    }
    AudioMetrics metrics;portENTER_CRITICAL(&audioMux);metrics=audioMetrics;portEXIT_CRITICAL(&audioMux);
    if(metrics.exhausted){revoke();portENTER_CRITICAL(&audioMux);audioMetrics.exhausted=false;portEXIT_CRITICAL(&audioMux);}
    publishAudio();
    const uint32_t now=millis();
    if(setupHandoff==SetupHandoff::ReplyPending&&
       ((int32_t)(now-handoffDeadline)>=0||(record.transport==RuntimeTransport::Ble&&disconnectedSetupSession.load()==ownerSession))){
      setupHandoff=SetupHandoff::Stopping;
      handoffDeadline=now+6000;
      stopProvision=true;
    }
    if(setupHandoff==SetupHandoff::Stopping){
      if(provisioningEnded.exchange(false)){
        setupHandoff=SetupHandoff::Idle;
        setupStopped=true;
        bleOn=false;
        staOff=record.transport==RuntimeTransport::Ble;
        Serial.printf("[SETUP] stop_end manager_deinitialized controller=%d\n",esp_bt_controller_get_status());
        if(staOff){
          revoke();hostRetryAt=0;startedAt=now;lastBeacon=lastOnline=lastState=0;
          ignoreStaEvents=true;
          stage="reconnecting";
        }
      }else if((int32_t)(now-handoffDeadline)>=0){
        setupHandoff=SetupHandoff::Idle;
        fatal=true;error("HostError","setup_handoff","provisioning_end_timeout");
        Serial.println("[SETUP] provisioning_end_timeout");
      }
    }
    if(rebootAt&&(int32_t)(millis()-rebootAt)>=0){rebootAt=0;reboot=true;}
    bool audioGate=false;portENTER_CRITICAL(&audioMux);audioGate=audioShared.gate&&audioMetrics.stable;portEXIT_CRITICAL(&audioMux);
    uint32_t reconnectTick=now%1500;
    lit=fatal?(now%200<100):comboAt?(now%160<80):stage=="identify"?(now%300<150):bleOn?(now%1000<200):
        audioGate?true:runtimeInputInhibited?(now%WAKE_LED_PERIOD_MS<WAKE_LED_PERIOD_MS/2):
        wakeLedOn(now)?true:(authenticated&&versionOK)?(now%2000<80):(reconnectTick<100||(reconnectTick>=250&&reconnectTick<350));
  }
  reportBleCapture(false);
  // BLE shutdown can wait for callbacks. Never hold their shared-state lock
  // across shutdown, reboot, or the loop's scheduling delay.
  if(stopProvision){
    Serial.println("[SETUP] stop_begin");
    WiFiProv.endProvision();
  }
  if(setupStopped){
    esp_event_handler_unregister(PROTOCOMM_TRANSPORT_BLE_EVENT,PROTOCOMM_TRANSPORT_BLE_DISCONNECTED,onSetupDisconnect);
  }
  if(staOff){
    udp.stop();udpOn=false;
    WiFi.setAutoReconnect(false);
    const bool stopped=WiFi.getMode()==WIFI_OFF||(WiFi.mode(WIFI_OFF)&&WiFi.getMode()==WIFI_OFF);
    Serial.printf("[SETUP] sta_off=%u\n",stopped);
    if(!stopped){fatal=true;error("HostError","ble_runtime","sta_off_failed");}
  }
  serviceRuntimeLifecycle();
  if(reboot)ESP.restart();
  if(sleepPreparing){serviceSleepPreparation();delay(5);return;}
  static uint32_t lastMetrics=0;if(millis()-lastMetrics>=10000){lastMetrics=millis();printAudioStatus();if(record.transport==RuntimeTransport::Ble)Serial.printf("[BLE] mtu=%u sent=%lu drops=%lu\n",runtimeMtu.load(),(unsigned long)bleSent,(unsigned long)bleDrops);}
  digitalWrite(LED,lit?LOW:HIGH);delay(5);
}
