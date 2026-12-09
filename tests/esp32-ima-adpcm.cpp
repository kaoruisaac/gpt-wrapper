#include "../ESP32 V2/firmware/adpcm_vectors.h"
#include "../ESP32 V2/firmware/ima_adpcm.h"
#ifdef GPTW_TEST_MBEDTLS
#include "../ESP32 V2/firmware/audio_crypto.h"
#include "../ESP32 V2/firmware/audio_vectors.h"
#endif
#include <cassert>
#include <cstring>
#include <iostream>
#include <string>

template <size_t N>
void fromHex(const std::string &hex, uint8_t (&bytes)[N]) {
  assert(hex.size() == 2 * N);
  for (size_t i = 0; i < N; ++i)
    bytes[i] = uint8_t(std::stoul(hex.substr(2 * i, 2), nullptr, 16));
}

int main() {
  std::string name, pcmHex, blockHex;
  unsigned initialIndex, finalIndex;
  unsigned checked = 0;
  uint8_t pcm[ImaAdpcm::SAMPLES * 2] = {}, block[ImaAdpcm::BLOCK] = {};
  while (std::cin >> name >> initialIndex >> finalIndex >> pcmHex >> blockHex) {
    uint8_t expected[ImaAdpcm::BLOCK];
    fromHex(pcmHex, pcm);
    fromHex(blockHex, expected);
    assert(initialIndex <= 88 && finalIndex <= 88);
    uint8_t index = initialIndex;
    std::memset(block, 0xff, sizeof(block));
    assert(ImaAdpcm::encode(pcm, index, block));
    assert(std::memcmp(block, expected, sizeof(block)) == 0);
    assert(index == finalIndex);
    assert(block[0] == pcm[0] && block[1] == pcm[1] && block[2] == initialIndex);
    assert(block[3] == 0 && (block[sizeof(block) - 1] & 0xf0) == 0);
    ++checked;
  }
  assert(checked == 7 && std::cin.eof());
  uint8_t invalidIndex = 89;
  assert(!ImaAdpcm::encode(pcm, invalidIndex, block));
  std::cout << "PASS: " << checked << " independent IMA ADPCM blocks\n";

#ifdef GPTW_TEST_MBEDTLS
  uint8_t key[32], context[22], material[44], packet[P8::PACKET];
  for (size_t i = 0; i < 32; ++i) key[i] = uint8_t(i);
  for (size_t i = 0; i < P8::PCM; ++i) pcm[i] = uint8_t(i);
  fromHex("AABBCCDDEEFF00112233445566778899aabbccddeeff", context);
  assert(P8::derive(key, context, material));
  assert(std::memcmp(material, VECTOR_MATERIAL, sizeof(material)) == 0);
  assert(P8::encrypt(material, context, 0, 1, pcm, packet));
  assert(std::memcmp(packet, VECTOR_PACKET, P8::PACKET) == 0);

  std::memset(packet, 0xab, sizeof(packet));
  assert(P8::encryptAdpcm(material, context, 1, 1, VECTOR_ADPCM_BLOCK, packet));
  assert(std::memcmp(packet, VECTOR_ADPCM_PACKET, P8::ADPCM_PACKET) == 0);
  assert(packet[P8::ADPCM_PACKET] == 0xab);
  assert(!P8::encryptAdpcm(material, context, P8::LIMIT, 1, VECTOR_ADPCM_BLOCK, packet));
  assert(!P8::encryptAdpcm(material, context, 2, 0, VECTOR_ADPCM_BLOCK, packet));
  std::cout << "PASS: firmware HKDF/AES-GCM PCM and IMA ADPCM vectors\n";
#endif
}
