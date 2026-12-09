const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const hostToken = "test-host-capability";
const source = fs.readFileSync(path.join(__dirname, "../src/microphone_route.js"), "utf8");

function harness(hostname = "chatgpt.com", { mac = false, provider, iframe = false } = {}) {
  const messages = [], listeners = {}, calls = [], tracks = [];
  let inputs = [];
  let enumerations = 0, trackId = null, reject = null, delayed = null, now = 10000;
  let supported = { echoCancellation: true, noiseSuppression: true, autoGainControl: true };
  let captureSettings = { echoCancellation: false, noiseSuppression: false, autoGainControl: false };
  let alreadyEnded = false, videoTracks = [], noAudio = false;
  const document = {
    body: null,
    addEventListener(type, fn) { listeners[type] = fn; },
  };
  const track = id => {
    const handlers = {};
    return {
      id, stopped: false, readyState: alreadyEnded ? "ended" : "live", muted: false,
      getSettings: () => ({ deviceId: id, ...captureSettings }),
      addEventListener: (type, fn) => { handlers[type] = fn; },
      stop() { this.stopped = true; this.readyState = "ended"; handlers.ended?.(); },
      end() { this.readyState = "ended"; handlers.ended?.(); },
      mute() { this.muted = true; handlers.mute?.(); },
    };
  };
  const mediaDevices = {
    getUserMedia(constraints) {
      calls.push(constraints);
      if (reject) return Promise.reject(Object.assign(new Error(reject), { name: reject }));
      const id = trackId || constraints.audio?.deviceId?.exact || "A";
      const t = track(id); if (!noAudio) tracks.push(t);
      const video = constraints.video ? [track("camera")] : [];
      videoTracks.push(...video);
      const stream = {
        getAudioTracks: () => noAudio ? [] : [t],
        getTracks: () => [...(noAudio ? [] : [t]), ...video],
      };
      if (delayed) return new Promise((resolve, rejectPromise) => {
        const finish = () => resolve(stream);
        finish.reject = name => rejectPromise(Object.assign(new Error(name), { name }));
        delayed.push(finish);
      });
      return Promise.resolve(stream);
    },
    getSupportedConstraints: () => supported,
    enumerateDevices: async () => { enumerations++; return inputs; },
    addEventListener(type, fn) { listeners[type] = fn; },
  };
  const original = mediaDevices.getUserMedia;
  const window = {
    chrome: { webview: { postMessage: raw => messages.push(JSON.parse(raw)) } },
    addEventListener() {},
  };
  window.top = iframe ? {} : window;
  const injected = source
    .replace("/*GPT_WRAPPER_MACOS*/false", String(mac))
    .replace("/*GPT_WRAPPER_MIC_TOKEN*/null", JSON.stringify(mac ? hostToken : null))
    .replace("/*GPT_WRAPPER_PROVIDER*/null", JSON.stringify(provider ?? null));
  vm.runInNewContext(injected, {
    window, document, navigator: { mediaDevices },
    location: { protocol: "https:", hostname },
    console, DOMException, Promise, Date: { now: () => now },
  });
  const click = label => {
    let prevented = false;
    listeners.click?.({
      target: { closest: () => ({ getAttribute: () => label }) },
      preventDefault() { prevented = true; },
      stopImmediatePropagation() {},
    });
    return prevented;
  };
  return {
    window, mediaDevices, messages, calls, tracks, click, videoTracks,
    setSupported(value) { supported = value; },
    setSettings(value) { captureSettings = value; },
    setEnded() { alreadyEnded = true; },
    setNoAudio() { noAudio = true; },
    setInputs(next) { inputs = next; },
    original,
    enumerations: () => enumerations,
    deviceChangeInstalled: () => !!listeners.devicechange,
    forceTrack: id => { trackId = id; },
    rejectWith: name => { reject = name; },
    delayCaptures: () => { delayed = []; return delayed; },
    releaseDelay: () => { delayed = null; },
    advance: ms => { now += ms; },
  };
}
const B = { mode: "device", deviceId: "B", label: "External microphone", groupId: "gB" };
const A = { mode: "device", deviceId: "A", label: "System microphone", groupId: "gA" };
const audio = () => ({ audio: { noiseSuppression: true, echoCancellation: false, deviceId: "default" }, video: false });

(async () => {
  const untrusted = harness("example.com");
  assert.equal(untrusted.window.__GPT_WRAPPER_MIC_ROUTE__, undefined);
  assert.equal(harness("chatgpt.com", { mac: true, iframe: true }).window.__GPT_WRAPPER_MIC_ROUTE__, undefined);
  assert.equal(harness("claude.ai", { mac: true, provider: "chatgpt" }).window.__GPT_WRAPPER_MIC_ROUTE__, undefined);

  const h = harness();
  assert.equal(h.click("聽寫"), true, "Dictation waits for its initial policy");
  assert.equal(h.calls.length, 0, "injection never opens the microphone");
  h.window.__GPT_WRAPPER_MIC_ROUTE__.configure({ mode: "default" }, 1);
  const defaultConstraints = audio();
  h.click("聽寫");
  await h.mediaDevices.getUserMedia(defaultConstraints);
  assert.equal(h.calls.at(-1), defaultConstraints, "Windows Default is unchanged");
  assert.equal(h.enumerations(), 0);

  h.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 2);
  h.click("聽寫");
  const input = audio();
  await h.mediaDevices.getUserMedia(input);
  assert.equal(h.calls.at(-1).audio.deviceId.exact, "B");
  assert.equal(h.calls.at(-1).audio.noiseSuppression, true);
  assert.equal(h.calls.at(-1).audio.echoCancellation, false);
  assert.equal(input.audio.deviceId, "default", "original constraints unchanged");
  assert.equal(h.messages.at(-1).event, "captureVerified");
  await h.mediaDevices.getUserMedia({ audio: true });
  assert.equal(h.calls.at(-1).audio.deviceId.exact, "B", "second stream still exact");
  h.tracks.at(-1).end();
  assert.equal(h.messages.filter(msg => msg.event === "error").length, 0,
    "normal ended event must not invalidate the microphone");
  h.click("Start Voice");
  const voice = { audio: { deviceId: { ideal: "A" } }, video: false };
  await h.mediaDevices.getUserMedia(voice);
  assert.equal(h.calls.at(-1).audio.deviceId.exact, "B", "Voice Stream 1 uses the chosen input");
  assert.equal(h.calls.at(-1).audio.deviceId.ideal, undefined);
  await h.mediaDevices.getUserMedia({ audio: true });
  assert.equal(h.calls.at(-1).audio.deviceId.exact, "B", "Voice Stream 2 also uses the chosen input");
  assert.equal(h.messages.filter(msg => msg.event === "captureVerified").at(-1).purpose, "voice");
  assert.equal(voice.audio.deviceId.ideal, "A", "native Voice constraints are never mutated");
  h.click("聽寫"); h.click("Stop");
  await h.mediaDevices.getUserMedia(voice);
  assert.equal(h.calls.at(-1), voice, "Stop invalidates Dictation ticket");
  assert.equal(h.enumerations(), 0);
  assert.equal(h.deviceChangeInstalled(), false);

  const tabs = Array.from({ length: 3 }, () => harness());
  for (const tab of tabs) {
    tab.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 2);
    assert.equal(tab.enumerations(), 0, "new tabs cannot proactively enumerate");
    assert.equal(tab.deviceChangeInstalled(), false);
    tab.click("聽寫");
  }
  for (const tab of tabs) {
    await tab.mediaDevices.getUserMedia({ audio: true });
    assert.equal(tab.calls.at(-1).audio.deviceId.exact, "B");
  }
  // Failure on tab 2 does not touch tabs 1 or 3 or require re-selection.
  const failed = tabs[1];
  failed.click("聽寫");
  failed.rejectWith("NotFoundError");
  await assert.rejects(failed.mediaDevices.getUserMedia({ audio: true }), { name: "NotFoundError" });
  const errors = failed.messages.filter(msg => msg.event === "error");
  assert.equal(errors.length, 1);
  assert.equal(errors[0].attempt, failed.messages.filter(msg => msg.event === "attempt").at(-1).attempt);
  await assert.rejects(failed.mediaDevices.getUserMedia({ audio: true }), /capture failed/,
    "same failed attempt must not fall back to native Default");
  assert.equal(failed.calls.at(-1).audio.deviceId.exact, "B");
  failed.rejectWith(null);
  assert.equal(failed.click("聽寫"), false, "next click is permitted");
  await failed.mediaDevices.getUserMedia({ audio: true });
  assert.equal(failed.calls.at(-1).audio.deviceId.exact, "B");
  for (const good of [tabs[0], tabs[2]]) {
    good.click("聽寫");
    await good.mediaDevices.getUserMedia({ audio: true });
    assert.equal(good.messages.filter(msg => msg.event === "error").length, 0);
  }

  const permission = harness();
  permission.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  permission.click("聽寫");
  permission.rejectWith("NotAllowedError");
  await assert.rejects(permission.mediaDevices.getUserMedia({ audio: true }));
  assert.equal(permission.messages.at(-1).reason, "permission");
  permission.rejectWith(null);
  permission.click("聽寫");
  await permission.mediaDevices.getUserMedia({ audio: true });

  const mismatch = harness();
  mismatch.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  mismatch.click("聽寫");
  mismatch.forceTrack("A");
  await assert.rejects(mismatch.mediaDevices.getUserMedia({ audio: true }), /does not match/);
  assert.equal(mismatch.tracks.at(-1).stopped, true);
  assert.equal(mismatch.messages.at(-1).reason, "mismatch");
  mismatch.forceTrack(null);
  mismatch.click("聽寫");
  await mismatch.mediaDevices.getUserMedia({ audio: true });
  assert.equal(mismatch.calls.at(-1).audio.deviceId.exact, "B");

  const switching = harness();
  switching.window.__GPT_WRAPPER_MIC_ROUTE__.configure(A, 1);
  switching.click("聽寫");
  await switching.mediaDevices.getUserMedia({ audio: true });
  switching.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 2);
  assert.equal(switching.tracks.at(-1).stopped, true, "switching sources stops old track");
  await switching.mediaDevices.getUserMedia({ audio: true });
  assert.equal(switching.calls.at(-1).audio.deviceId.exact, "B");
  switching.window.__GPT_WRAPPER_MIC_ROUTE__.configure(A, 1);
  await switching.mediaDevices.getUserMedia({ audio: true });
  assert.equal(switching.calls.at(-1).audio.deviceId.exact, "B", "stale sync ignored");

  const lateError = harness();
  lateError.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  lateError.click("聽寫");
  const delayedError = lateError.delayCaptures();
  const afterStop = lateError.mediaDevices.getUserMedia({ audio: true });
  lateError.click("Stop");
  delayedError[0].reject("NotFoundError");
  await assert.rejects(afterStop, { name: "NotFoundError" });
  assert.equal(lateError.messages.filter(msg => msg.event === "error").length, 1,
    "failure after PTT Up still cancels any pending Send");

  const late = harness();
  late.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  late.click("聽寫");
  const pending = late.delayCaptures();
  const oldCapture = late.mediaDevices.getUserMedia({ audio: true });
  late.click("聽寫"); // new attempt supersedes the pending old one
  pending[0]();
  await assert.rejects(oldCapture, /does not match/);
  assert.equal(late.tracks[0].stopped, true);
  assert.equal(late.messages.filter(msg => msg.event === "error").length, 0,
    "an old async capture cannot error a new Dictation attempt");
  const defaultVoice = harness();
  assert.equal(defaultVoice.click("Start Voice"), true, "Voice must wait for initial preference");
  defaultVoice.window.__GPT_WRAPPER_MIC_ROUTE__.configure({ mode: "default" }, 1);
  defaultVoice.click("Start Voice");
  const nativeVoice = { audio: { deviceId: { ideal: "A" } }, video: false };
  const result = defaultVoice.mediaDevices.getUserMedia(nativeVoice);
  assert.equal(defaultVoice.calls.at(-1), nativeVoice, "Windows Default Voice preserves native constraints");
  await result;
  await defaultVoice.mediaDevices.getUserMedia({ audio: true });
  assert.equal(defaultVoice.calls.at(-1).audio, true, "both Default Voice captures remain native");
  defaultVoice.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 2);
  assert.equal(defaultVoice.tracks.every(track => track.stopped), true,
    "switching from Default to selected device stops classified Voice streams");

  const voiceFailure = harness();
  voiceFailure.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  voiceFailure.click("Start Voice");
  voiceFailure.rejectWith("NotFoundError");
  await assert.rejects(voiceFailure.mediaDevices.getUserMedia({ audio: true }), { name: "NotFoundError" });
  const voiceErrors = voiceFailure.messages.filter(msg => msg.event === "error");
  assert.equal(voiceErrors.length, 1);
  assert.equal(voiceErrors[0].purpose, "voice", "host can separate Voice from PTT failures");
  await assert.rejects(voiceFailure.mediaDevices.getUserMedia({ audio: true }), /capture failed/);
  voiceFailure.rejectWith(null);
  voiceFailure.click("Start Voice");
  await voiceFailure.mediaDevices.getUserMedia({ audio: true });
  assert.equal(voiceFailure.calls.at(-1).audio.deviceId.exact, "B",
    "Voice can retry without Settings unlock");

  const voiceMismatch = harness();
  voiceMismatch.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  voiceMismatch.click("Start Voice");
  voiceMismatch.forceTrack("A");
  await assert.rejects(voiceMismatch.mediaDevices.getUserMedia({ audio: true }), /does not match/);
  assert.equal(voiceMismatch.tracks.at(-1).stopped, true);
  assert.equal(voiceMismatch.messages.filter(msg => msg.event === "error").at(-1).purpose, "voice");
  voiceMismatch.forceTrack(null);
  voiceMismatch.click("Start Voice");
  await voiceMismatch.mediaDevices.getUserMedia({ audio: true });

  const bounded = harness();
  bounded.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  bounded.click("Start Voice");
  bounded.advance(8001);
  const unrelated = { audio: true, video: false };
  await bounded.mediaDevices.getUserMedia(unrelated);
  assert.equal(bounded.calls.at(-1), unrelated,
    "expired Voice gesture cannot rewrite unrelated capture");
  bounded.click("Start Voice");
  await bounded.mediaDevices.getUserMedia({ audio: true });
  bounded.advance(2000);
  await bounded.mediaDevices.getUserMedia({ audio: true });
  assert.equal(bounded.calls.at(-1).audio.deviceId.exact, "B",
    "Voice rolling window includes its second stream");
  bounded.advance(13000);
  await bounded.mediaDevices.getUserMedia(unrelated);
  assert.equal(bounded.calls.at(-1), unrelated,
    "Voice classification closes after the bounded follow-on window");
  bounded.click("聽寫");
  await bounded.mediaDevices.getUserMedia({ audio: true });
  assert.equal(bounded.calls.at(-1).audio.deviceId.exact, "B",
    "Dictation still works after Voice expires");

  const voiceSwitch = harness();
  voiceSwitch.window.__GPT_WRAPPER_MIC_ROUTE__.configure(A, 1);
  voiceSwitch.click("Start Voice");
  const delayedVoice = voiceSwitch.delayCaptures();
  const inFlight = voiceSwitch.mediaDevices.getUserMedia({ audio: true });
  voiceSwitch.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 2);
  delayedVoice[0]();
  await assert.rejects(inFlight, /does not match/);
  assert.equal(voiceSwitch.tracks.at(-1).stopped, true, "in-flight Voice must not keep old device");
  assert.equal(voiceSwitch.messages.filter(msg => msg.event === "error").length, 0,
    "stale Voice completion must not error a newer preference");
  voiceSwitch.releaseDelay();
  voiceSwitch.click("Start Voice");
  await voiceSwitch.mediaDevices.getUserMedia({ audio: true });
  assert.equal(voiceSwitch.calls.at(-1).audio.deviceId.exact, "B");

  const voiceStopped = harness();
  voiceStopped.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  voiceStopped.click("Start Voice");
  await voiceStopped.mediaDevices.getUserMedia({ audio: true });
  voiceStopped.window.__GPT_WRAPPER_MIC_ROUTE__.configure({ mode: "default" }, 2);
  assert.equal(voiceStopped.tracks.at(-1).stopped, true);
  const fallbackNative = { audio: true };
  voiceStopped.click("Start Voice");
  await voiceStopped.mediaDevices.getUserMedia(fallbackNative);
  assert.equal(voiceStopped.calls.at(-1), fallbackNative);

  const racing = harness();
  racing.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  racing.click("聽寫");
  const racingPromises = racing.delayCaptures();
  const oldDictation = racing.mediaDevices.getUserMedia({ audio: true });
  racing.click("Start Voice");
  racingPromises[0].reject("NotFoundError");
  await assert.rejects(oldDictation, { name: "NotFoundError" });
  assert.equal(racing.messages.filter(msg => msg.event === "error").length, 0,
    "old Dictation failure cannot cancel a newer Voice gesture");


  const leaseId = "11111111-1111-4111-8111-111111111111";
  const leaseTab = harness();
  leaseTab.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  leaseTab.setInputs([{ kind: "audioinput", deviceId: "origin-cable", label: "CABLE Output (VB-Audio Virtual Cable)" }]);
  leaseTab.click("Start Voice");
  await leaseTab.mediaDevices.getUserMedia({ audio: true });
  const ongoingVoice = leaseTab.tracks.at(-1);
  await leaseTab.window.__GPT_WRAPPER_MIC_ROUTE__.installDictationLease(leaseId);
  assert.equal(ongoingVoice.stopped, false, "installing a lease leaves Voice tracks alone");
  assert.equal(leaseTab.calls.length, 1, "install only enumerates; no capture before PTT Start");
  assert.equal(leaseTab.messages.at(-1).event, "applied");
  leaseTab.click("聽寫");
  const windows = { audio: { echoCancellation: true, noiseSuppression: { exact: true }, autoGainControl: true } };
  await leaseTab.mediaDevices.getUserMedia(windows);
  assert.equal(leaseTab.calls.at(-1).audio.echoCancellation, true);
  assert.equal(leaseTab.calls.at(-1).audio.noiseSuppression, windows.audio.noiseSuppression);
  assert.equal(leaseTab.calls.at(-1).audio.autoGainControl, true);
  const deviceTrack = leaseTab.tracks.at(-1);
  assert.equal(leaseTab.calls.at(-1).audio.deviceId.exact, "origin-cable");
  assert(leaseTab.messages.some(m => m.kind === "gpt-wrapper-device-route" && m.event === "captureVerified" && m.lease === leaseId));
  leaseTab.window.__GPT_WRAPPER_MIC_ROUTE__.revokeDictationLease(leaseId);
  assert.equal(deviceTrack.stopped, true);
  assert.equal(ongoingVoice.stopped, false, "revoke only stops this lease's Dictation tracks");
  leaseTab.click("聽寫");
  await leaseTab.mediaDevices.getUserMedia({ audio: true });
  assert.equal(leaseTab.calls.at(-1).audio.deviceId.exact, "B", "preference restored without a global policy change");

  const claudeMacLease = harness("claude.ai", { mac: true, provider: "claude" });
  claudeMacLease.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  const macCable = { kind: "audioinput", deviceId: "mac-cable", label: "BlackHole 2ch" };
  claudeMacLease.setInputs([macCable, { ...macCable, deviceId: "default" },
    { ...macCable, deviceId: "other", label: "BlackHole 2ch Monitor" }]);
  await claudeMacLease.window.__GPT_WRAPPER_MIC_ROUTE__.installDictationLease(leaseId, "BlackHole 2ch", hostToken);
  assert.equal(claudeMacLease.messages.at(-1).event, "applied");
  claudeMacLease.click("口述輸入");
  await claudeMacLease.mediaDevices.getUserMedia({ audio: true });
  assert.equal(claudeMacLease.calls.at(-1).audio.deviceId.exact, "mac-cable");
  claudeMacLease.window.__GPT_WRAPPER_MIC_ROUTE__.revokeDictationLease(leaseId, hostToken);
  claudeMacLease.setInputs([macCable, { ...macCable, deviceId: "duplicate" }]);
  await claudeMacLease.window.__GPT_WRAPPER_MIC_ROUTE__.installDictationLease(leaseId, "BlackHole 2ch", hostToken);
  assert.equal(claudeMacLease.messages.at(-1).event, "failed");

  const lateLease = harness();
  lateLease.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  lateLease.setInputs([{ kind: "audioinput", deviceId: "origin-cable", label: "CABLE Output (VB-Audio Virtual Cable)" }]);
  await lateLease.window.__GPT_WRAPPER_MIC_ROUTE__.installDictationLease(leaseId);
  lateLease.click("聽寫");
  const delayedLeaseCaptures = lateLease.delayCaptures();
  const leasedInFlight = lateLease.mediaDevices.getUserMedia({ audio: true });
  lateLease.window.__GPT_WRAPPER_MIC_ROUTE__.revokeDictationLease(leaseId);
  delayedLeaseCaptures[0]();
  await assert.rejects(leasedInFlight, { name: "NotReadableError" });
  assert.equal(lateLease.tracks.at(-1).stopped, true);
  assert(!lateLease.messages.some(m => m.kind === "gpt-wrapper-device-route" && m.event === "captureVerified"));

  const absentCable = harness();
  absentCable.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  await absentCable.window.__GPT_WRAPPER_MIC_ROUTE__.installDictationLease(leaseId);
  assert.equal(absentCable.calls.length, 0);
  assert(absentCable.messages.some(m => m.kind === "gpt-wrapper-device-route" && m.event === "failed"));

  // macOS: the host passes the exact label of the UID-verified BlackHole
  // endpoint. Only that one input may be leased; CABLE/hardware never match.
  const macLease = harness("chatgpt.com", { mac: true, provider: "chatgpt" });
  macLease.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  macLease.setInputs([
    { kind: "audioinput", deviceId: "builtin", label: "MacBook Pro Microphone" },
    { kind: "audioinput", deviceId: "cable", label: "CABLE Output (VB-Audio Virtual Cable)" },
    { kind: "audioinput", deviceId: "origin-blackhole", label: "BlackHole 2ch" },
  ]);
  await macLease.window.__GPT_WRAPPER_MIC_ROUTE__.installDictationLease(leaseId, "BlackHole 2ch", hostToken);
  assert.equal(macLease.messages.at(-1).event, "applied");
  macLease.click("聽寫");
  const video = Object.freeze({ width: 320 });
  const original = Object.freeze({ audio: Object.freeze({
    deviceId: "default", echoCancellation: true, noiseSuppression: { exact: true },
    autoGainControl: true, sampleSize: 16,
    advanced: Object.freeze([Object.freeze({ deviceId: "default", echoCancellation: true, channelCount: 1 })]),
  }), video });
  const pendingMac = macLease.delayCaptures();
  const macPromise = macLease.mediaDevices.getUserMedia(original);
  const requested = macLease.calls.at(-1);
  assert.equal(requested.audio.deviceId.exact, "origin-blackhole");
  assert.equal(requested.audio.echoCancellation.exact, false);
  assert.equal(requested.audio.noiseSuppression, false);
  assert.equal(requested.audio.autoGainControl, false);
  assert.equal(requested.audio.sampleSize, 16);
  assert.equal(requested.audio.advanced[0].channelCount, 1);
  assert.equal(requested.audio.advanced[0].deviceId, undefined);
  assert.equal(requested.audio.advanced[0].echoCancellation, undefined);
  assert.equal(original.audio.advanced[0].echoCancellation, true);
  assert.equal(requested.video, video);
  assert.equal(original.audio.echoCancellation, true);
  assert.equal(original.audio.noiseSuppression.exact, true);
  const deviceEvents = h => h.messages.filter(m => m.kind === "gpt-wrapper-device-route");
  assert.deepEqual(deviceEvents(macLease).map(m => m.event), ["applied", "attempt", "captureRequested"]);
  pendingMac[0]();
  await macPromise;
  const verified = deviceEvents(macLease).at(-1);
  assert.equal(verified.event, "captureVerified");
  assert.equal(verified.evidence.exactIdMatch, true);
  assert.equal(verified.evidence.settings.echoCancellation, false);
  assert(!JSON.stringify(deviceEvents(macLease)).includes("origin-blackhole"));
  macLease.tracks.at(-1).mute();
  assert.equal(deviceEvents(macLease).at(-1).event, "muted");
  macLease.tracks.at(-1).end();
  assert.equal(deviceEvents(macLease).at(-1).evidence.reason, "ended");
  assert.equal(deviceEvents(macLease).filter(m => m.event === "failed").length, 1);
  // WebKit silently returning the hardware mic is rejected, not accepted.
  const macMismatch = harness("chatgpt.com", { mac: true });
  macMismatch.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  macMismatch.setInputs([{ kind: "audioinput", deviceId: "origin-blackhole", label: "BlackHole 2ch" }]);
  await macMismatch.window.__GPT_WRAPPER_MIC_ROUTE__.installDictationLease(leaseId, "BlackHole 2ch", hostToken);
  macMismatch.click("聽寫");
  macMismatch.forceTrack("builtin");
  await assert.rejects(macMismatch.mediaDevices.getUserMedia({ audio: true }), { name: "NotReadableError" });
  assert.equal(macMismatch.tracks.at(-1).stopped, true);
  assert(!macMismatch.messages.some(m => m.kind === "gpt-wrapper-device-route" && m.event === "captureVerified"));
  // Hidden labels (no capture grant yet), duplicates and a CABLE-only Mac all fail closed.
  for (const inputs of [
    [{ kind: "audioinput", deviceId: "x1", label: "" }, { kind: "audioinput", deviceId: "x2", label: "" }],
    [{ kind: "audioinput", deviceId: "b1", label: "BlackHole 2ch" }, { kind: "audioinput", deviceId: "b2", label: "BlackHole 2ch" }],
    [{ kind: "audioinput", deviceId: "cable", label: "CABLE Output (VB-Audio Virtual Cable)" }],
  ]) {
    const tab = harness("chatgpt.com", { mac: true });
    tab.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
    tab.setInputs(inputs);
    await tab.window.__GPT_WRAPPER_MIC_ROUTE__.installDictationLease(leaseId, "BlackHole 2ch", hostToken);
    assert.equal(tab.calls.length, 0, "no capture is opened to discover labels");
    assert.equal(tab.messages.filter(m => m.kind === "gpt-wrapper-device-route").at(-1).event, "failed");
  }
  // A malformed label never installs a lease.
  const badLabel = harness();
  badLabel.window.__GPT_WRAPPER_MIC_ROUTE__.configure(B, 1);
  await badLabel.window.__GPT_WRAPPER_MIC_ROUTE__.installDictationLease(leaseId, 42);
  assert.equal(badLabel.messages.filter(m => m.kind === "gpt-wrapper-device-route").length, 0);
  badLabel.click("聽寫");
  await badLabel.mediaDevices.getUserMedia({ audio: true });
  assert.equal(badLabel.calls.at(-1).audio.deviceId.exact, "B");

  async function macHarness() {
    const h = harness("chatgpt.com", { mac: true, provider: "chatgpt" });
    h.setInputs([{ ...macCable, deviceId: "chatgpt-origin-id" }]);
    await h.window.__GPT_WRAPPER_MIC_ROUTE__.configure({ mode: "default" }, 1);
    await h.window.__GPT_WRAPPER_MIC_ROUTE__.installDictationLease(leaseId, macCable.label, hostToken);
    return h;
  }

  for (const [configure, reason, errorName, opens] of [
    [h => h.setSupported({}), "processingUnsupported", "OverconstrainedError", false],
    [h => h.setSettings({}), "processingUnverified", "NotReadableError", true],
    [h => h.setSettings({ echoCancellation: true }), "processingEnabled", "NotReadableError", true],
    [h => h.setSettings({ echoCancellation: "all" }), "processingEnabled", "NotReadableError", true],
    [h => h.setSettings({ echoCancellation: false, noiseSuppression: true }), "processingEnabled", "NotReadableError", true],
    [h => h.setSettings({ echoCancellation: false, autoGainControl: true }), "processingEnabled", "NotReadableError", true],
    [h => h.setEnded(), "ended", "NotReadableError", true],
    [h => h.setNoAudio(), "mismatch", "NotReadableError", true],
    [h => h.rejectWith("OverconstrainedError"), "constraints", "OverconstrainedError", true],
    [h => h.rejectWith("NotAllowedError"), "permission", "NotAllowedError", true],
  ]) {
    const h = await macHarness();
    configure(h);
    h.click("聽寫");
    await assert.rejects(h.mediaDevices.getUserMedia({ audio: true, video: true }), { name: errorName });
    assert.equal(h.calls.length, Number(opens), reason);
    assert(h.tracks.every(t => t.stopped));
    assert(h.videoTracks.every(t => t.stopped), "reject stops every returned track including video");
    assert.equal(deviceEvents(h).filter(m => m.event === "failed").length, 1);
    assert.equal(deviceEvents(h).at(-1).evidence.reason, reason);
    assert(!deviceEvents(h).some(m => m.event === "captureVerified"), reason);
    await assert.rejects(h.mediaDevices.getUserMedia({ audio: true }), { name: "NotReadableError" });
    assert.equal(h.calls.length, Number(opens), "never retries using processed or default audio");
  }

  const optional = await macHarness();
  optional.setSupported({ echoCancellation: true });
  optional.setSettings({ echoCancellation: false });
  optional.click("聽寫");
  await optional.mediaDevices.getUserMedia({ audio: true });
  assert.equal(deviceEvents(optional).at(-1).evidence.settings.autoGainControl, null);
  assert.equal(deviceEvents(optional).at(-1).evidence.settings.noiseSuppression, null);

  const recovering = await macHarness();
  const routing = recovering.window.__GPT_WRAPPER_MIC_ROUTE__;
  recovering.rejectWith("NotAllowedError");
  recovering.click("聽寫");
  await assert.rejects(recovering.mediaDevices.getUserMedia({ audio: true }));
  routing.revokeDictationLease(leaseId, hostToken);
  recovering.rejectWith(null);
  await routing.installDictationLease("22222222-2222-4222-8222-222222222222", macCable.label, hostToken);
  recovering.click("聽寫");
  await recovering.mediaDevices.getUserMedia({ audio: true });
  assert.equal(deviceEvents(recovering).at(-1).event, "captureVerified");

  for (const terminate of [
    h => h.click("Stop"),
    h => h.window.__GPT_WRAPPER_MIC_ROUTE__.revokeDictationLease(leaseId, hostToken),
    h => h.window.__GPT_WRAPPER_MIC_ROUTE__.configure({ mode: "default" }, 2),
  ]) {
    const delayed = await macHarness();
    delayed.click("聽寫");
    const captures = delayed.delayCaptures();
    const inFlight = delayed.mediaDevices.getUserMedia({ audio: true, video: true });
    terminate(delayed);
    captures[0]();
    await assert.rejects(inFlight, { name: "NotReadableError" });
    assert(delayed.tracks[0].stopped && delayed.videoTracks[0].stopped);
    assert(!deviceEvents(delayed).some(m => m.event === "captureVerified"));
  }

  const forged = harness("chatgpt.com", { mac: true, provider: "chatgpt" });
  forged.setInputs([macCable]);
  const forgedRoute = forged.window.__GPT_WRAPPER_MIC_ROUTE__;
  forgedRoute.configure({ mode: "default" }, 1);
  await forgedRoute.installDictationLease(leaseId, macCable.label);
  assert.equal(forged.enumerations(), 0, "a page cannot install a macOS lease without the host token");
  assert.equal(Object.isFrozen(forgedRoute), true);
  assert.equal(forgedRoute.hasDictationLease(), false);
  await forgedRoute.installDictationLease(leaseId, macCable.label, hostToken);
  forgedRoute.revokeDictationLease(leaseId);
  assert.equal(forgedRoute.hasDictationLease(), true);
  forgedRoute.revokeDictationLease(leaseId, hostToken);

  const scope = await macHarness();
  for (const label of [null, "Start Voice", "聽寫"]) {
    if (label) scope.click(label);
    const appRequest = { audio: { echoCancellation: true }, video: false };
    await scope.mediaDevices.getUserMedia(appRequest);
    assert.equal(scope.calls.at(-1), appRequest, "unclassified, Voice, and ordinary Dictation keep native capture");
  }
  assert(!deviceEvents(scope).some(m => m.event === "captureVerified"));

  console.log("Microphone routing tests passed: multiple tabs, native Default, dual-stream Voice, retries, mismatch, bounded tickets, preference changes and stale requests.");
})().catch(error => { console.error(error); process.exitCode = 1; });
