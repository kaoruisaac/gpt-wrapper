#pragma once
#include <driver/gpio.h>
#include <driver/i2s_pdm.h>
#include "audio_crypto.h"
#include "audio_vectors.h"
#if GPTW_BLE_AUDIO_ADPCM
#include "adpcm_vectors.h"
#endif

// Writers use the control lock while provisioning is active. The worker only
// reads snapshots and never touches mutable session Strings or controls.
struct AudioSnapshot {
  uint32_t generation = 0, epoch = 0, edgeUs = 0, permissionAt = 0, ackAt = 0;
  bool capture = false, gate = false, valid = false, quiesce = false, ble = false;
  uint8_t material[44] = {}, device[6] = {}, ip[4] = {};
};
struct AudioMetrics {
  uint32_t sent=0, sendErrors=0, readErrors=0, discarded=0, cryptoErrors=0;
  uint32_t firstFrameUs=0, maxFrameUs=0;
  bool exhausted=false, open=false, stable=false, quiet=false;
  uint32_t initErrors=0;
};
struct BleCaptureStats {
  uint32_t generation=0, segment=0, startedAt=0, lastAt=0;
  uint32_t captured=0, codecOk=0, codecFail=0, cryptoFail=0, bytes=0;
  uint32_t queued=0, busy=0, rejected=0, firstSeq=0, lastSeq=0;
};
static BleCaptureStats bleCapture, bleCaptureFinished;
static uint32_t bleCaptureSummaryOverwrites=0;
static std::atomic<bool> bleCaptureSummaryReady{false};
portMUX_TYPE audioMux = portMUX_INITIALIZER_UNLOCKED;
AudioSnapshot audioShared;
AudioMetrics audioMetrics;
TaskHandle_t audioTask = nullptr;
bool audioCryptoPassed = false;
#if GPTW_BLE_AUDIO_ADPCM
static bool bleAdpcmPassed = false;
#endif
uint32_t audioEdgeUs = 0;
String audioSession;
constexpr gpio_num_t PDM_CLK=GPIO_NUM_42, PDM_DATA=GPIO_NUM_41;
constexpr uint32_t AUDIO_READ_TIMEOUT_MS=40;
constexpr unsigned PDM_SETTLE_FRAMES=2;
constexpr unsigned PDM_DMA_BUFFERS=4;

bool hexDecode(const String &s, uint8_t *out, size_t len) {
  if (s.length() != len*2) return false;
  for (size_t i=0; i<len; ++i) {
    char b[3] = {s[2*i],s[2*i+1],0}; char *end;
    out[i] = strtoul(b,&end,16); if (*end) return false;
  }
  return true;
}

bool audioSelfTest() {
  uint8_t key[32], context[22], material[44], pcm[640], packet[P8::PACKET];
  for (size_t i=0; i<32; ++i) key[i]=i;
  for (size_t i=0; i<640; ++i) pcm[i]=uint8_t(i);
  if (!hexDecode("AABBCCDDEEFF00112233445566778899aabbccddeeff",context,22)) return false;
  return P8::derive(key,context,material) && !memcmp(material,VECTOR_MATERIAL,44) &&
      P8::encrypt(material,context,0,1,pcm,packet) && !memcmp(packet,VECTOR_PACKET,P8::PACKET);
}

#if GPTW_BLE_AUDIO_ADPCM
static bool adpcmSelfTest() {
  uint8_t pcm[P8::PCM], block[ImaAdpcm::BLOCK], packet[P8::ADPCM_PACKET], index=0;
  uint8_t material[44];
  for (size_t i=0; i<ImaAdpcm::SAMPLES; ++i) {
    const uint16_t value = uint16_t(int32_t(i)*173-28000);
    pcm[2*i]=uint8_t(value); pcm[2*i+1]=uint8_t(value>>8);
  }
  memcpy(material,VECTOR_MATERIAL,sizeof(material));
  return ImaAdpcm::encode(pcm,index,block) &&
      !memcmp(block,VECTOR_ADPCM_BLOCK,sizeof(block)) &&
      P8::encryptAdpcm(material,VECTOR_PACKET+6,1,1,block,packet) &&
      !memcmp(packet,VECTOR_ADPCM_PACKET,sizeof(packet));
}
#endif

// Copy one completed capture on the main loop so the audio worker never logs per frame.
static void logBleCapture(const BleCaptureStats &stats,const char *phase,uint32_t overwrites) {
  if(!stats.captured)return;
  Serial.printf("[BLE-AUDIO-CAPTURE] phase=%s generation=%u segment=%u from_ms=%u to_ms=%u elapsed_ms=%u codec=%s first_seq=%u last_seq=%u captured=%u codec_ok=%u codec_fail=%u crypto_fail=%u bytes=%u queued=%u busy=%u rejected=%u summary_overwrites=%u\n",
    phase,stats.generation,stats.segment,stats.startedAt,stats.lastAt,uint32_t(stats.lastAt-stats.startedAt),
    GPTW_BLE_AUDIO_ADPCM?"ima_adpcm":"pcm",stats.firstSeq,stats.lastSeq,stats.captured,stats.codecOk,stats.codecFail,
    stats.cryptoFail,stats.bytes,stats.queued,stats.busy,stats.rejected,overwrites);
}

void reportBleCapture(bool periodic) {
  if(!periodic&&!bleCaptureSummaryReady.load())return;
  BleCaptureStats stats;
  uint32_t overwrites=0;
  portENTER_CRITICAL(&audioMux);
  if(periodic)stats=bleCapture;
  else if(bleCaptureFinished.captured){
    stats=bleCaptureFinished;
    bleCaptureFinished={};
    bleCaptureSummaryReady=false;
    overwrites=bleCaptureSummaryOverwrites;
    bleCaptureSummaryOverwrites=0;
  }
  portEXIT_CRITICAL(&audioMux);
  logBleCapture(stats,periodic?"active":"end",overwrites);
}

void publishAudio() {
  const bool valid = !fatal && !rebootAt && !runtimeInputInhibited && !sleepPreparing &&
      authenticated && versionOK && record.state==PAIRED && !bleOn && runtimeTransportReady() && audioCryptoPassed;
  const String session = dn + hn;
  AudioSnapshot next;
  portENTER_CRITICAL(&audioMux); next = audioShared; portEXIT_CRITICAL(&audioMux);
  if (session != audioSession) {
    audioSession = session;
    ++next.generation;
    next.valid = false;
    next.gate = false;
    memset(next.material,0,sizeof(next.material));
  }
  if (valid && !next.valid) {
      uint8_t context[22];
      if (hexDecode(device+dn+hn,context,22) &&
          ([&](){uint8_t key[32];bool ok=runtimeKey(key)&&P8::derive(key,context,next.material);memset(key,0,32);return ok;})()) {
        next.valid = true;
        memcpy(next.device,context,6);
        for (int i=0;i<4;++i) next.ip[i]=hostIP[i];
      } else Serial.println("AUDIO_DEGRADED HKDF error; muted");
  }
  const bool eligible = valid && dictationReady && runtimeArmed && ptt && !submit &&
      rawPtt && !rawSubmit && !comboAt && controlMode=="TALK" && audioLeaseCurrent(millis());
  if (!eligible) captureRequested=false;
  next.capture = next.valid && captureRequested;
  next.gate = next.capture && permitted;
  next.quiesce = sleepPreparing;
  next.ble=record.transport==RuntimeTransport::Ble;
  next.permissionAt=lastG;next.ackAt=lastAck;
  if(next.epoch!=segmentSeq)audioEdgeUs=micros();
  next.epoch = segmentSeq;
  next.edgeUs = audioEdgeUs;
  portENTER_CRITICAL(&audioMux);
  const bool changed = next.capture!=audioShared.capture || next.gate!=audioShared.gate ||
      next.generation!=audioShared.generation || next.epoch!=audioShared.epoch || next.quiesce!=audioShared.quiesce;
  audioShared = next;
  portEXIT_CRITICAL(&audioMux);
  if (changed && audioTask) xTaskNotifyGive(audioTask);
}

bool idlePdmClock() {
  // Return CLK from the I2S matrix to a low GPIO output.
  return gpio_reset_pin(PDM_CLK)==ESP_OK && gpio_set_level(PDM_CLK,0)==ESP_OK &&
      gpio_set_pull_mode(PDM_CLK,GPIO_FLOATING)==ESP_OK && gpio_set_direction(PDM_CLK,GPIO_MODE_OUTPUT)==ESP_OK;
}

esp_err_t startPdm(i2s_chan_handle_t &channel) {
  // Direct driver ownership allows deleting a partially initialized channel.
  i2s_chan_config_t channelConfig=I2S_CHANNEL_DEFAULT_CONFIG(I2S_NUM_AUTO,I2S_ROLE_MASTER);
  channelConfig.dma_desc_num=PDM_DMA_BUFFERS;
  channelConfig.dma_frame_num=320;
  esp_err_t result=i2s_new_channel(&channelConfig,nullptr,&channel);
  if (result!=ESP_OK) return result;
  i2s_pdm_rx_config_t config={};
  config.clk_cfg=I2S_PDM_RX_CLK_DEFAULT_CONFIG(16000);
  config.slot_cfg=I2S_PDM_RX_SLOT_DEFAULT_CONFIG(I2S_DATA_BIT_WIDTH_16BIT,I2S_SLOT_MODE_MONO);
  config.gpio_cfg.clk=PDM_CLK;
  config.gpio_cfg.din=PDM_DATA;
  result=i2s_channel_init_pdm_rx_mode(channel,&config);
  return result==ESP_OK ? i2s_channel_enable(channel) : result;
}

bool stopPdm(i2s_chan_handle_t &channel, bool &enabled) {
  if (enabled) {
    if (i2s_channel_disable(channel)!=ESP_OK) return false;
    enabled=false;
  }
  if (channel) {
    if (i2s_del_channel(channel)!=ESP_OK) return false;
    channel=nullptr;
  }
  return idlePdmClock();
}

AudioSnapshot readAudioSnapshot() {
  portENTER_CRITICAL(&audioMux);
  const AudioSnapshot snapshot=audioShared;
  portEXIT_CRITICAL(&audioMux);
  return snapshot;
}

bool captureStillAllowed(const AudioSnapshot &snapshot) {
  const uint32_t now=millis();
  return snapshot.capture && now-snapshot.permissionAt<1200 && now-snapshot.ackAt<2000 &&
      digitalRead(PTT)==LOW && digitalRead(SUBMIT)!=LOW;
}

void audioWorker(void *) {
  WiFiUDP audioUdp; // Sole owner: never shared with loop's control socket.
  i2s_chan_handle_t channel=nullptr;
  uint8_t pcm[640], packet[P8::PACKET];
  uint32_t generation=0, attemptedEpoch=0, lastEpoch=0;
  uint64_t sequence=0;
#if GPTW_BLE_AUDIO_ADPCM
  uint8_t adpcmIndex=0;
#endif
  bool bleCaptureActive=false;
  bool socketReady=false, enabled=false, quiet, gateWasOpen=false;
  unsigned settleFrames=0;
  portENTER_CRITICAL(&audioMux); quiet=audioMetrics.quiet; portEXIT_CRITICAL(&audioMux);
  for (;;) {
    // A change during processing leaves a notification pending for the idle wait.
    ulTaskNotifyTake(pdTRUE,0);
    const AudioSnapshot before=readAudioSnapshot();
    const bool requested=captureStillAllowed(before);
    const bool newGeneration=before.generation!=generation;
    const bool newSegment=newGeneration || before.epoch!=attemptedEpoch;
    if (bleCaptureActive && (!requested || newSegment || !before.gate)) {
      portENTER_CRITICAL(&audioMux);
      if(bleCaptureFinished.captured)++bleCaptureSummaryOverwrites;
      bleCaptureFinished=bleCapture;
      bleCaptureSummaryReady=true;
      bleCapture={};
      portEXIT_CRITICAL(&audioMux);
      bleCaptureActive=false;
    }
    if (!requested || newSegment || !enabled) {
      if (!quiet) {
        if (socketReady) audioUdp.stop();
        socketReady=false;
        quiet=stopPdm(channel,enabled);
        portENTER_CRITICAL(&audioMux);
        audioMetrics.open=enabled;
        audioMetrics.stable=false;
        audioMetrics.quiet=quiet;
        portEXIT_CRITICAL(&audioMux);
        if (!quiet) Serial.println("AUDIO_DEGRADED PDM shutdown failed");
      }
      if (newGeneration) {
        generation=before.generation;
        sequence=0;
        attemptedEpoch=lastEpoch=0;
      }
      if (!quiet || !requested || before.epoch==attemptedEpoch) {
        if (!requested && before.capture) attemptedEpoch=before.epoch;
        ulTaskNotifyTake(pdTRUE,portMAX_DELAY);
        continue;
      }

      portENTER_CRITICAL(&audioMux);
      const bool currentRequest=audioShared.capture && audioShared.generation==generation &&
          audioShared.epoch==before.epoch;
      if (currentRequest) audioMetrics.quiet=false;
      portEXIT_CRITICAL(&audioMux);
      if (!currentRequest) continue;

      quiet=false;
      attemptedEpoch=before.epoch;
#if GPTW_BLE_AUDIO_ADPCM
      adpcmIndex=0;
#endif
      const esp_err_t result=startPdm(channel);
      enabled=result==ESP_OK;
      if (!enabled) {
        portENTER_CRITICAL(&audioMux); ++audioMetrics.initErrors; portEXIT_CRITICAL(&audioMux);
        Serial.printf("AUDIO_DEGRADED PDM init failed: %s\n",esp_err_to_name(result));
        continue;
      }
      portENTER_CRITICAL(&audioMux); audioMetrics.open=true; portEXIT_CRITICAL(&audioMux);
      settleFrames=PDM_SETTLE_FRAMES;
      gateWasOpen=false;
      continue;
    }

    // Discard queued DMA and the first completed frame at the grant boundary.
    const bool firstAuthorized=before.gate && !gateWasOpen;
    gateWasOpen=before.gate;
    size_t got=0;
    if (firstAuthorized) {
      for (unsigned i=0;i<PDM_DMA_BUFFERS;++i) {
        if (i2s_channel_read(channel,pcm,sizeof(pcm),&got,0)!=ESP_OK) break;
      }
    }
    const uint32_t began=micros();
    const esp_err_t readResult=i2s_channel_read(channel,pcm,sizeof(pcm),&got,AUDIO_READ_TIMEOUT_MS);
    if (readResult!=ESP_OK || got!=sizeof(pcm) || micros()-began>60000) {
      gateWasOpen=false;
      portENTER_CRITICAL(&audioMux); ++audioMetrics.readErrors; portEXIT_CRITICAL(&audioMux);
      vTaskDelay(1); continue;
    }
    const AudioSnapshot current=readAudioSnapshot();
    const bool settling=settleFrames!=0;
    if (settling && --settleFrames==0) {
      portENTER_CRITICAL(&audioMux); audioMetrics.stable=true; portEXIT_CRITICAL(&audioMux);
    }
    if (settling || firstAuthorized || !before.gate || !current.gate ||
        before.generation!=current.generation || before.epoch!=current.epoch) {
      portENTER_CRITICAL(&audioMux); ++audioMetrics.discarded; portEXIT_CRITICAL(&audioMux);
      continue;
    }
    if (sequence >= P8::LIMIT) {
      portENTER_CRITICAL(&audioMux); audioMetrics.exhausted=true; portEXIT_CRITICAL(&audioMux);
      vTaskDelay(1); continue;
    }
    if (!current.ble && !socketReady) socketReady=audioUdp.begin(3336);
    if (!current.ble && !socketReady) {
      portENTER_CRITICAL(&audioMux); ++audioMetrics.sendErrors; portEXIT_CRITICAL(&audioMux);
      vTaskDelay(pdMS_TO_TICKS(20)); continue;
    }
    // Allocate once even if encoding, encryption or send fails; IV is never reused.
    const uint64_t frameSequence=sequence++;
    if(current.ble){
      bool encoded=true;
      bool encrypted=false;
#if GPTW_BLE_AUDIO_ADPCM
      uint8_t block[ImaAdpcm::BLOCK];
      encoded=bleAdpcmPassed && ImaAdpcm::encode(pcm,adpcmIndex,block);
      if(encoded)encrypted=P8::encryptAdpcm(current.material,current.device,frameSequence,current.epoch,block,packet);
#else
      encrypted=P8::encrypt(current.material,current.device,frameSequence,current.epoch,pcm,packet);
#endif
      const auto result=encrypted ? bleQueueAudio(packet,P8::BLE_PACKET,generation,current.epoch) : BleAudioEnqueue::Rejected;
      const uint32_t now=millis();
      portENTER_CRITICAL(&audioMux);
      if(!bleCaptureActive){
        bleCapture.generation=generation;
        bleCapture.segment=current.epoch;
        bleCapture.startedAt=now;
        bleCapture.firstSeq=uint32_t(frameSequence);
        bleCaptureActive=true;
      }
      bleCapture.lastAt=now;
      bleCapture.lastSeq=uint32_t(frameSequence);
      ++bleCapture.captured;
      if(encoded)++bleCapture.codecOk;
      else ++bleCapture.codecFail;
      if(encrypted){
        bleCapture.bytes+=P8::BLE_PACKET;
        if(result==BleAudioEnqueue::Queued){
          ++bleCapture.queued;
          ++audioMetrics.sent;
          const uint32_t elapsed=micros()-began;
          if(elapsed>audioMetrics.maxFrameUs)audioMetrics.maxFrameUs=elapsed;
          if(lastEpoch!=current.epoch){audioMetrics.firstFrameUs=micros()-current.edgeUs;lastEpoch=current.epoch;}
        }else{
          if(result==BleAudioEnqueue::Busy)++bleCapture.busy;
          else ++bleCapture.rejected;
          ++audioMetrics.sendErrors;
        }
      }else{
        if(encoded)++bleCapture.cryptoFail;
        ++audioMetrics.cryptoErrors;
      }
      portEXIT_CRITICAL(&audioMux);
      continue;
    }
    if (!P8::encrypt(current.material,current.device,frameSequence,current.epoch,pcm,packet)) {
      portENTER_CRITICAL(&audioMux); ++audioMetrics.cryptoErrors; portEXIT_CRITICAL(&audioMux);
      continue;
    }
    IPAddress target(current.ip[0],current.ip[1],current.ip[2],current.ip[3]);
    if (!audioUdp.beginPacket(target,3333) || audioUdp.write(packet,sizeof(packet))!=sizeof(packet)) {
      portENTER_CRITICAL(&audioMux); ++audioMetrics.sendErrors; portEXIT_CRITICAL(&audioMux);
      continue;
    }
    const AudioSnapshot check=readAudioSnapshot();
    if (!check.gate || check.generation!=generation || check.epoch!=current.epoch ||
        micros()-began>60000 || !captureStillAllowed(check)) continue;
    const bool ok=audioUdp.endPacket();
    portENTER_CRITICAL(&audioMux);
    if (ok) {
      ++audioMetrics.sent;
      uint32_t elapsed=micros()-began;
      if (elapsed>audioMetrics.maxFrameUs) audioMetrics.maxFrameUs=elapsed;
      if (lastEpoch!=current.epoch) { audioMetrics.firstFrameUs=micros()-current.edgeUs; lastEpoch=current.epoch; }
    } else ++audioMetrics.sendErrors;
    portEXIT_CRITICAL(&audioMux);
    vTaskDelay(1);
  }
}

void startAudio() {
  audioMetrics.quiet=idlePdmClock();
  if (!audioMetrics.quiet) Serial.println("AUDIO_DEGRADED idle PDM clock configuration failed");
  audioCryptoPassed=audioSelfTest();
  Serial.println(audioCryptoPassed ? "AUDIO_CRYPTO_SELFTEST PASS" : "AUDIO_DEGRADED crypto selftest FAIL (muted)");
  if (!audioCryptoPassed) return;
#if GPTW_BLE_AUDIO_ADPCM
  bleAdpcmPassed=adpcmSelfTest();
  Serial.println(bleAdpcmPassed ? "BLE_AUDIO_CODEC IMA_ADPCM SELFTEST PASS" : "BLE_AUDIO_CODEC IMA_ADPCM SELFTEST FAIL (BLE audio muted)");
#else
  Serial.println("BLE_AUDIO_CODEC PCM");
#endif
  if (xTaskCreatePinnedToCore(audioWorker,"p8-audio",8192,nullptr,1,&audioTask,0)!=pdPASS)
    Serial.println("AUDIO_DEGRADED task allocation failed; controls continue");
}

void printAudioStatus() {
  AudioMetrics m;
  portENTER_CRITICAL(&audioMux); m=audioMetrics; portEXIT_CRITICAL(&audioMux);
  Serial.printf("[AUDIO] task=%d pdm_open=%d pcm_stable=%d gate=%d init_errors=%lu sent=%lu send_errors=%lu read_errors=%lu discarded=%lu crypto_errors=%lu first_frame_us=%lu max_frame_work_us=%lu\n",
    audioTask!=nullptr,m.open,m.stable,readAudioSnapshot().gate,(unsigned long)m.initErrors,(unsigned long)m.sent,(unsigned long)m.sendErrors,(unsigned long)m.readErrors,
    (unsigned long)m.discarded,(unsigned long)m.cryptoErrors,(unsigned long)m.firstFrameUs,(unsigned long)m.maxFrameUs);
}

bool bleAudioAllowed(uint32_t generation,uint32_t epoch){
  const AudioSnapshot s=readAudioSnapshot();
  return s.ble&&s.gate&&s.valid&&(!generation||s.generation==generation)&&s.epoch==epoch&&captureStillAllowed(s);
}
