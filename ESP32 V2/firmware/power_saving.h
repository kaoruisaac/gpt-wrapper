#pragma once
#include <driver/rtc_io.h>
#include <esp_sleep.h>

enum class PowerState { Active, Standby, Preparing, Sleeping, WakeReconnecting };
constexpr uint32_t STANDBY_AFTER_IDLE_MS=5000;
constexpr uint32_t SLEEP_AFTER_IDLE_MS=30*60*1000;
constexpr uint32_t BUTTON_RELEASE_MS=25;
constexpr uint32_t AUDIO_QUIESCE_TIMEOUT_MS=500;
constexpr uint32_t WIFI_PS_RETRY_MS=1000;
constexpr uint32_t WAKE_LED_PERIOD_MS=240;
constexpr uint32_t WAKE_LED_READY_MS=600;
constexpr uint64_t BUTTON_WAKE_PINS=(1ULL<<PTT)|(1ULL<<SUBMIT)|(1ULL<<SWITCH_TAB);

PowerState powerState=PowerState::Active;
uint32_t lastButtonActivity=0,sleepPreparedAt=0,lastPolicyFailure=0,wakeReadyAt=0;
uint8_t previousButtonMask=0,entryIrqMask=0;
bool modemSleep=false,policyFailed=false,ext1Armed=false,wakeReadyPulse=false;
portMUX_TYPE sleepEntryMux=portMUX_INITIALIZER_UNLOCKED;
bool sleepEntryPress=false;

void setPowerState(PowerState state,const char *name){
  if(powerState==state)return;
  powerState=state;
  Serial.printf("[POWER] %s\n",name);
}

void configureButtonInputs(){
  for(gpio_num_t pin:BUTTON_PINS)pinMode(pin,INPUT_PULLUP);
}

uint8_t readButtonMask(){
  return (digitalRead(PTT)==LOW?1:0)|(digitalRead(SUBMIT)==LOW?2:0)|(digitalRead(SWITCH_TAB)==LOW?4:0);
}

bool pairedPowerRuntime(){
  return record.state==PAIRED&&!bleOn&&!fatal&&!stopAt&&!rebootAt;
}

bool applyModemSleep(bool enabled,uint32_t now){
  if(record.transport==RuntimeTransport::Ble){modemSleep=false;policyFailed=false;return true;}
  if(modemSleep==enabled&&!policyFailed)return true;
  if(policyFailed&&now-lastPolicyFailure<WIFI_PS_RETRY_MS)return false;
  if(!WiFi.setSleep(enabled?WIFI_PS_MIN_MODEM:WIFI_PS_NONE)){
    Serial.printf("[POWER] Wi-Fi PS change failed (modem=%d)\n",enabled);
    policyFailed=true;
    lastPolicyFailure=now;
    return false;
  }
  modemSleep=enabled;
  policyFailed=false;
  return true;
}

void updatePowerInput(uint32_t now,uint8_t mask){
  const bool active=mask||previousButtonMask||ptt||submit||switchTabPressed;
  previousButtonMask=mask;
  if(active||!pairedPowerRuntime())lastButtonActivity=now;
  if(record.transport==RuntimeTransport::Ble&&active&&powerState==PowerState::Standby)setPowerState(PowerState::Active,"Active (BLE)");
  if((active||!pairedPowerRuntime()||runtimeInputInhibited||policyFailed)&&
     (modemSleep||policyFailed)&&applyModemSleep(false,now)&&!runtimeInputInhibited){
    setPowerState(PowerState::Active,"Active");
  }
}

bool armAfterWake(uint32_t now,uint8_t mask){
  if(mask||now-lastButtonActivity<BUTTON_RELEASE_MS||pairedStaNeedsConfig||modemSleep||policyFailed||
     !runtimeTransportReady()||!authenticated||!versionOK||!rawHost)return false;
  runtimeInputInhibited=false;
  runtimeArmed=true;
  submitArmed=true;
  wakeReadyAt=now;
  wakeReadyPulse=true;
  setPowerState(PowerState::Active,"Active (wake ready)");
  return true;
}

bool wakeLedOn(uint32_t now){
  if(wakeReadyPulse&&now-wakeReadyAt>=WAKE_LED_READY_MS)wakeReadyPulse=false;
  return wakeReadyPulse;
}

void IRAM_ATTR latchSleepEntryPress(void *){
  portENTER_CRITICAL_ISR(&sleepEntryMux);
  sleepEntryPress=true;
  portEXIT_CRITICAL_ISR(&sleepEntryMux);
}

esp_err_t armWakePins(){
  portENTER_CRITICAL(&sleepEntryMux);
  sleepEntryPress=false;
  portEXIT_CRITICAL(&sleepEntryMux);
  esp_err_t result=gpio_install_isr_service(ESP_INTR_FLAG_IRAM);
  if(result!=ESP_OK&&result!=ESP_ERR_INVALID_STATE)return result;
  for(size_t i=0;i<sizeof(BUTTON_PINS)/sizeof(BUTTON_PINS[0]);++i){
    const gpio_num_t pin=BUTTON_PINS[i];
    result=gpio_set_intr_type(pin,GPIO_INTR_NEGEDGE);
    if(result!=ESP_OK)return result;
    result=gpio_isr_handler_add(pin,latchSleepEntryPress,nullptr);
    if(result!=ESP_OK)return result;
    entryIrqMask|=1U<<i;
    result=rtc_gpio_pullup_en(pin);
    if(result==ESP_OK)result=rtc_gpio_pulldown_dis(pin);
    if(result!=ESP_OK)return result;
  }
  // The falling-edge latch covers driver shutdown. EXT1 remains level-sensitive
  // on the RTC GPIOs while asleep, using their internal pull-ups.
  result=esp_sleep_enable_ext1_wakeup_io(BUTTON_WAKE_PINS,ESP_EXT1_WAKEUP_ANY_LOW);
  ext1Armed=result==ESP_OK;
  return result;
}

void restoreWakePins(bool attemptedSleep){
  if(ext1Armed){
    const esp_err_t result=esp_sleep_disable_ext1_wakeup_io(BUTTON_WAKE_PINS);
    if(result!=ESP_OK)Serial.printf("[POWER] EXT1 cleanup failed: %s\n",esp_err_to_name(result));
    ext1Armed=false;
  }
  for(size_t i=0;i<sizeof(BUTTON_PINS)/sizeof(BUTTON_PINS[0]);++i){
    const gpio_num_t pin=BUTTON_PINS[i];
    if(entryIrqMask&(1U<<i))gpio_isr_handler_remove(pin);
    gpio_set_intr_type(pin,GPIO_INTR_DISABLE);
    if(attemptedSleep)rtc_gpio_deinit(pin);
  }
  entryIrqMask=0;
  configureButtonInputs();
}

bool pressedDuringPreparation(){
  portENTER_CRITICAL(&sleepEntryMux);
  const bool pressed=sleepEntryPress;
  portEXIT_CRITICAL(&sleepEntryMux);
  return pressed||readButtonMask();
}

void resetButtonEvidence(){
  pttDebounce={};submitDebounce={};switchDebounce={};
  rawPtt=rawSubmit=ptt=submit=switchTabPressed=comboLatched=false;
  comboAt=0;
}

void finishSleepPreparation(bool suppressInput){
  sleepPreparing=false;
  runtimeInputInhibited=runtimeInputInhibited||suppressInput;
  resetButtonEvidence();
  previousButtonMask=readButtonMask();
  lastButtonActivity=millis();
  wakeReadyPulse=false;
  publishAudio();
  if(runtimeInputInhibited)setPowerState(PowerState::WakeReconnecting,"Wake/Reconnecting");
  else if(modemSleep)setPowerState(PowerState::Standby,"Standby (sleep aborted)");
  else setPowerState(PowerState::Active,"Active (sleep aborted)");
}

void resetRuntimeNetwork(){
  udp.stop();
  udpOn=false;
  xQueueReset(wifiEvents);
  wifiEventOverflow=false;
  hostIP=IPAddress();
  hostPort=3335;
  startedAt=lastBeacon=lastOnline=lastState=hostRetryAt=0;
  hostRetryMs=retryMs=5000;
}

void updatePowerIdle(uint32_t now){
  if(!pairedPowerRuntime()||previousButtonMask||ptt||submit||switchTabPressed||comboAt)return;
  const uint32_t idle=now-lastButtonActivity;
  if(idle>=SLEEP_AFTER_IDLE_MS&&!captureRequested&&!hasPendingControl()&&!readButtonMask()){
    const esp_err_t result=armWakePins();
    if(result!=ESP_OK){
      restoreWakePins(false);
      Serial.printf("[POWER] Wake pin setup failed: %s\n",esp_err_to_name(result));
      lastButtonActivity=now;
      return;
    }
    sleepPreparing=true;
    sleepPreparedAt=now;
    setPowerState(PowerState::Preparing,"Preparing light sleep");
    // Subsequent passes produce no heartbeat/snapshot traffic. Revoke also
    // drops the two coalescing slots, clears raw evidence and retires the nonce.
    revoke();
  }else if(idle>=STANDBY_AFTER_IDLE_MS&&powerState==PowerState::Active&&
           runtimeTransportReady()&&!readButtonMask()&&applyModemSleep(true,now)){
    setPowerState(PowerState::Standby,"Standby");
  }
}

// Called without the provisioning lock, with input and networking quiesced.
void serviceSleepPreparation(){
  if(pressedDuringPreparation()){
    restoreWakePins(false);
    if(modemSleep||policyFailed)applyModemSleep(false,millis());
    finishSleepPreparation(true);
    return;
  }
  portENTER_CRITICAL(&audioMux);
  const bool audioQuiet=audioMetrics.quiet;
  portEXIT_CRITICAL(&audioMux);
  if(!audioQuiet){
    if(millis()-sleepPreparedAt>=AUDIO_QUIESCE_TIMEOUT_MS){
      restoreWakePins(false);
      Serial.println("[POWER] Audio shutdown timed out");
      finishSleepPreparation(pressedDuringPreparation());
    }
    return;
  }

  ignoreStaEvents=true;
  const bool autoReconnect=WiFi.getAutoReconnect();
  WiFi.setAutoReconnect(false);
  resetRuntimeNetwork();
  const bool bleMode=record.transport==RuntimeTransport::Ble;
  const bool bleStopped=!bleMode||stopRuntimeBle();
  const bool wifiStopped=WiFi.mode(WIFI_OFF)&&WiFi.getMode()==WIFI_OFF;
  if(!bleStopped)Serial.println("[POWER] BLE stop failed; aborting sleep");
  if(!wifiStopped)Serial.println("[POWER] Wi-Fi stop failed");

  bool attemptedSleep=false;
  esp_err_t sleepResult=ESP_FAIL;
  if(wifiStopped&&bleStopped&&!pressedDuringPreparation()){
    digitalWrite(LED,HIGH);
    const bool ledHeld=gpio_hold_en(LED)==ESP_OK;
    const bool clockHeld=gpio_hold_en(PDM_CLK)==ESP_OK;
    if(!ledHeld||!clockHeld)Serial.println("[POWER] Sleep output hold failed");
    if(ledHeld&&clockHeld&&!pressedDuringPreparation()){
      setPowerState(PowerState::Sleeping,"Entering light sleep");
      // A press crossing this boundary is either latched or asserts EXT1.
      if(!pressedDuringPreparation()){
        attemptedSleep=true;
        sleepResult=esp_light_sleep_start();
      }
    }
    if(clockHeld&&gpio_hold_dis(PDM_CLK)!=ESP_OK)Serial.println("[POWER] PDM clock hold release failed");
    if(ledHeld&&gpio_hold_dis(LED)!=ESP_OK)Serial.println("[POWER] LED hold release failed");
  }
  restoreWakePins(attemptedSleep);
  const bool suppressInput=pressedDuringPreparation()||sleepResult==ESP_OK||
      sleepResult==ESP_ERR_SLEEP_REJECT;
  if(attemptedSleep&&sleepResult!=ESP_OK)
    Serial.printf("[POWER] Light sleep rejected: %s\n",esp_err_to_name(sleepResult));
  resetRuntimeNetwork();
  ignoreStaEvents=false;
  WiFi.setAutoReconnect(autoReconnect);
  stage="reconnecting";
  pairedStaNeedsConfig=!bleMode;
  policyFailed=false;
  lastWifiRetry=millis();
  if(bleMode){ignoreStaEvents=true;WiFi.setAutoReconnect(false);modemSleep=false;if(!startRuntimeBle())Serial.println("[POWER] BLE restart failed; will retry");}
  else if(startPairedStation()||wifiStopped)modemSleep=false;
  if(pairedStaNeedsConfig)Serial.println("[POWER] Paired STA setup failed; will retry");
  finishSleepPreparation(suppressInput||readButtonMask());
}
