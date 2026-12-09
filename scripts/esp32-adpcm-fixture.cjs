// Generate synthetic vectors independently of the firmware encoder/Rust decoder.
const { createCipheriv, createHash, hkdfSync } = require('node:crypto');
const { readFileSync, writeFileSync } = require('node:fs');
const path = require('node:path');
const root = path.join(__dirname, '..');
const pcmFixture = require('../src-tauri/tests/fixtures/p8au.json');

const steps = [
  7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60,
  66, 73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408,
  449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066,
  2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630,
  9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];
const bounds = (value, min, max) => Math.min(max, Math.max(min, value));
const ramp = i => i * 173 - 28000;
const signal = i => Math.round(
  (Math.sin(i * 2 * Math.PI * 220 / 16000) * 9000 +
   Math.sin(i * 2 * Math.PI * 660 / 16000) * 2100) * (0.65 + 0.25 * Math.sin(i / 45)),
);
function vector(name, sample, initialIndex) {
  const input = Buffer.alloc(640);
  const decoded = Buffer.alloc(640);
  const block = Buffer.alloc(164);
  let predictor = sample(0);
  let index = initialIndex;
  block.writeInt16LE(predictor);
  block[2] = index;
  input.writeInt16LE(predictor);
  decoded.writeInt16LE(predictor);
  let squared = 0;
  let maxError = 0;
  for (let i = 1; i < 320; i++) {
    const source = sample(i);
    input.writeInt16LE(source, 2 * i);
    const error = source - predictor;
    const step = steps[index];
    // Enumerate all magnitude thresholds and choose the largest code that fits.
    const thresholds = Array.from({length: 8}, (_, n) =>
      (n & 4 ? step : 0) + (n & 2 ? Math.floor(step / 2) : 0) +
      (n & 1 ? Math.floor(step / 4) : 0));
    const magnitude = thresholds.findLastIndex(value => value <= Math.abs(error));
    const code = magnitude + (error < 0 ? 8 : 0);
    block[4 + Math.floor((i - 1) / 2)] += (i % 2 ? 1 : 16) * code;
    const adjustment = thresholds[magnitude] + Math.floor(step / 8);
    predictor = bounds(predictor + (error < 0 ? -adjustment : adjustment), -32768, 32767);
    index = bounds(index + (magnitude < 4 ? -1 : 2 * (magnitude - 3)), 0, 88);
    decoded.writeInt16LE(predictor, 2 * i);
    squared += (predictor - source) ** 2;
    maxError = Math.max(maxError, Math.abs(predictor - source));
  }
  return {
    name, input: input.toString('hex'), block: block.toString('hex'),
    decoded: decoded.toString('hex'), finalIndex: index, squaredError: squared, maxError,
  };
}
const vectors = [
  vector('ramp', ramp, 0),
  vector('silence', () => 0, 0),
  vector('positive-saturation', i => i === 0 ? 30000 : 32767, 88),
  vector('negative-saturation', i => i === 0 ? -30000 : -32768, 88),
  vector('alternating', i => i % 2 ? 32767 : -32768, 0),
  vector('speech-like', signal, 0),
];
vectors.push(vector('speech-like-next', i => signal(i + 320), vectors.at(-1).finalIndex));

const key = Buffer.from(pcmFixture.key, 'hex');
const context = Buffer.from(pcmFixture.device + pcmFixture.dn + pcmFixture.hn, 'hex');
const material = Buffer.from(hkdfSync('sha256', key, context, 'GPTW-P8-AUDIO-v1', 44));
function packet(format, payload, seq) {
  const header = Buffer.from(pcmFixture.packet.slice(0, 64), 'hex');
  header[5] = format;
  header.writeBigUInt64BE(seq, 20);
  const iv = Buffer.concat([material.subarray(32, 36), header.subarray(20, 28)]);
  const cipher = createCipheriv('aes-256-gcm', material.subarray(0, 32), iv);
  cipher.setAAD(header);
  return Buffer.concat([header, cipher.update(payload), cipher.final(), cipher.getAuthTag()]);
}
if (packet(1, Buffer.from(pcmFixture.pcm, 'hex'), 0n).toString('hex') !== pcmFixture.packet) {
  throw new Error('Legacy PCM output changed');
}
const encrypted = packet(2, Buffer.from(vectors[0].block, 'hex'), 1n);
const fixture = { sequence: 1, segment: 1, packet: encrypted.toString('hex'),
  sha256: createHash('sha256').update(encrypted).digest('hex'), vectors };
function array(name, data) {
  const rows = data.toString('hex').match(/.{1,32}/g).map(row =>
    '  ' + row.match(/../g).map(byte => '0x' + byte).join(', ') + ',');
  return 'constexpr uint8_t ' + name + '[] = {\n' + rows.join('\n') + '\n};\n';
}
const header = '// Synthetic ramp known-answer vectors from scripts/esp32-adpcm-fixture.cjs.\n' +
  '#pragma once\n#include <stdint.h>\n' +
  array('VECTOR_ADPCM_BLOCK', Buffer.from(vectors[0].block, 'hex')) +
  array('VECTOR_ADPCM_PACKET', encrypted);

for (const [relativePath, contents] of Object.entries({
  'src-tauri/tests/fixtures/p8au-adpcm.json': JSON.stringify(fixture, null, 2) + '\n',
  'ESP32 V2/firmware/adpcm_vectors.h': header,
})) {
  const file = path.join(root, relativePath);
  if (process.argv.includes('--check')) {
    if (readFileSync(file, 'utf8') !== contents) throw new Error('Stale fixture: ' + relativePath);
  } else {
    writeFileSync(file, contents);
  }
}
