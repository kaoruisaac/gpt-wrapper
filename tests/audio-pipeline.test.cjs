const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const root = path.resolve(__dirname, '..');
const pipeline = fs.readFileSync(path.join(root, 'src-tauri/src/devices/audio_pipeline.rs'), 'utf8');
const macos = fs.readFileSync(path.join(root, 'src-tauri/src/devices/audio/macos_stream.rs'), 'utf8');
const audio = fs.readFileSync(path.join(root, 'src-tauri/src/devices/audio.rs'), 'utf8');

test('PCM opt-in is separate from metadata and returns before allocating rings', () => {
  const entry = pipeline.slice(pipeline.indexOf('pub(super) fn launch('), pipeline.indexOf('fn worker('));
  assert.match(entry, /var\("GPTW_AUDIO_PIPELINE"\)\.ok\(\)\?/);
  assert.ok(entry.indexOf('"ab" | "abc"') < entry.indexOf('private_dir(parent)'));
  assert.ok(entry.indexOf('private_dir(parent)') < entry.indexOf('Session::new()'));
  assert.doesNotMatch(entry, /diagnostics::enabled|default_input_device|build_input_stream/);
  assert.match(audio, /pipeline: None/);
});

test('tap placement preserves authentication, actual output and lock-miss data', () => {
  const receive = audio.slice(audio.indexOf('pub fn receive('), audio.indexOf('fn next('));
  assert.ok(receive.indexOf('codec.decode(') < receive.indexOf('s.decoded('));
  assert.ok(receive.indexOf('s.decoded(') < receive.indexOf('if late {'));
  const callback = audio.slice(audio.indexOf('move |out: &mut [T]'), audio.indexOf('move |_|', audio.indexOf('move |out: &mut [T]')));
  assert.ok(callback.indexOf('render_output(') < callback.indexOf('s.rendered(out, capture_flags)'));
  assert.doesNotMatch(callback, /\.lock\(|eprintln!|File|Vec::|thread::/);
  const generation = macos.slice(macos.indexOf('    fn render<T:'), macos.indexOf('fn lock<T>'));
  assert.match(generation, /!self.admit_data\(\) \|\| !self.current\(&b\)/);
  assert.match(generation, /self.miss_fence.try_lock\(\)/);
  assert.ok(generation.indexOf('render_ready(') < generation.indexOf('tap(out, flags)'));
  assert.match(generation, /tap\(out, 1\)/);
  assert.doesNotMatch(generation, /\.lock\(|eprintln!|File|Vec::|thread::/);
  const ringPush = pipeline.slice(pipeline.indexOf('fn push('), pipeline.indexOf('fn drain('));
  assert.doesNotMatch(ringPush, /Mutex|\.lock\(|eprintln!|File|Vec::|thread::/);
  assert.match(ringPush, /len > BLOCK/);
});

test('C requires explicit UID and never selects a default microphone', () => {
  assert.match(pipeline, /capture_uid_matches\(/);
  assert.match(pipeline, /GPTW_AUDIO_PIPELINE_CAPTURE_UID/);
  assert.doesNotMatch(pipeline, /default_input_device|default_output_device/);
  assert.match(pipeline, /default_input_config\(\)/);
  assert.match(pipeline, /macos_audio::still_present/);
});

test('offline analyzer validates generated WAV metadata, zeros and corruption', () => {
  const program = String.raw`
import importlib.util, json, pathlib, struct, tempfile
spec = importlib.util.spec_from_file_location('analyzer', 'scripts/audio-pipeline-analyze.py')
m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
temp = tempfile.TemporaryDirectory()
base = pathlib.Path(temp.name)
samples = [0.,0.,0.25,0.25,-0.25,-0.25,0.,0.]
data = struct.pack('<8f', *samples)
header = b'RIFF'+struct.pack('<I',48+len(data))+b'WAVEfmt '+struct.pack('<IHHIIHH',16,3,2,48000,384000,8,32)+b'fact'+struct.pack('<II',4,4)+b'data'+struct.pack('<I',len(data))
p = base/'synthetic.wav'; p.write_bytes(header+data)
a,rate,ch = m.read_wav(p)
r = m.analyze(a,rate,ch)
assert r['frames']==4 and r['zeroSamples']==4 and r['zeroRunsPerChannel']==4
assert r['peak']==0.25 and r['adjacentJumpsOver0_5']==0
assert abs(r['rms']-(0.03125**0.5))<1e-10
p.write_bytes(header+data[:-1])
try: m.read_wav(p)
except ValueError: pass
else: raise AssertionError('truncated WAV accepted')
p.unlink()
log = base/'operator.log'
def record(name, gen, **kw):
    return '[gptw-audio] '+json.dumps(dict(event=name, data=dict(generation=gen, **kw)))+'\n'
ordered = record('bridgeStreamOpenAttempt', 1)+record('bridgeStreamOpened', 1)
ordered += record('bridgeStreamStopped', 1, stopResult='paused_and_disposed')
ordered += record('bridgeStreamOpenAttempt', 2)+record('bridgeStreamOpened', 2)
log.write_text(ordered)
assert m.analyze_lifecycle(log)['orderingConflicts'] == []
log.write_text(ordered + record('bridgeStreamOpenAttempt', 3))
assert m.analyze_lifecycle(log)['orderingConflicts'] == [dict(previousGeneration=2, openAttempt=3)]
`;
  const result = spawnSync('python3', ['-B', '-c', program], { cwd: root, encoding: 'utf8' });
  assert.equal(result.status, 0, result.stderr || result.error?.message);
});
