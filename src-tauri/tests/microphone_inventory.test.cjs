const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const source = fs.readFileSync(path.join(__dirname, "../src/microphone_inventory.js"), "utf8");

function harness(hostname, config = {}) {
  const messages = [];
  let enumerated = 0, captured = 0, stopped = 0, live = false;
  const mediaDevices = {
    getUserMedia: async (constraints) => {
      captured++;
      assert.equal(constraints.audio, true);
      if (config.captureError) throw { name: config.captureError };
      if (config.pendingCapture) await config.pendingCapture;
      live = true;
      return { getTracks: () => [
        { stop() { stopped++; throw Error("first track threw"); } },
        { stop() { stopped++; live = false; } },
      ] };
    },
    enumerateDevices: async () => {
      enumerated++;
      if (config.expectLive) assert.equal(live, true, "enumeration runs while the permission stream is live");
      config.onEnumerate?.();
      if (config.pendingEnumeration) await config.pendingEnumeration;
      if (config.reject) throw { name: "NotAllowedError" };
      return config.raw ?? [
        { kind: "audioinput", deviceId: "default", groupId: "", label: "Default" },
        { kind: "audioinput", deviceId: "usb-1", groupId: "g1", label: config.private ? "" : "USB Mic" },
        { kind: "audioinput", deviceId: "usb-2", groupId: "g2", label: config.private ? "" : "USB Mic" },
        { kind: "audiooutput", deviceId: "speakers", groupId: "x", label: "Speakers" },
      ];
    },
  };
  const lifecycle = {};
  const window = {
    chrome: { webview: { postMessage: value => messages.push(JSON.parse(value)) } },
    addEventListener: (name, callback) => { lifecycle[name] = callback; },
    __GPT_WRAPPER_MIC_ROUTE__: { hasDictationLease: () => config.leaseActive },
  };
  window.top = config.iframe ? {} : window;
  const context = {
    window, location: { protocol: "https:", hostname, origin: `https://${hostname}` },
    navigator: { mediaDevices, permissions: { query: async () => ({ state: config.permission }) } },
  };
  vm.runInNewContext(source.replace("/*GPT_WRAPPER_MIC_TOKEN*/null", JSON.stringify(config.token ?? null)), context);
  return {
    window, messages, mediaDevices, lifecycle,
    get stopped() { return stopped; },
    get enumerated() { return enumerated; },
    get captured() { return captured; },
  };
}

(async () => {
  const untrusted = harness("example.com");
  assert.equal(untrusted.window.__GPT_WRAPPER_MIC_INVENTORY__, undefined);
  assert.equal(untrusted.enumerated, 0);

  const h = harness("chatgpt.com");
  assert.equal(h.enumerated, 0, "no implicit permission prompt or enumeration");
  await h.window.__GPT_WRAPPER_MIC_INVENTORY__.query("request-1");
  const result = h.messages[0];
  assert.equal(result.kind, "gpt-wrapper-microphone-inventory");
  assert.equal(result.requestId, "request-1");
  assert.equal(result.devices.length, 2, "exclude speakers and virtual default pseudo-device");
  assert.equal(result.devices[0].groupId, "g1");
  assert.equal(h.captured, 0);
  vm.runInNewContext(source, { window: h.window, location: { protocol: "https:", hostname: "chatgpt.com" }, navigator: { mediaDevices: {} } });
  assert.equal(typeof h.window.__GPT_WRAPPER_MIC_INVENTORY__.query, "function", "idempotent injection");

  const privateDevices = harness("chatgpt.com", { private: true });
  await privateDevices.window.__GPT_WRAPPER_MIC_INVENTORY__.query("request-2");
  assert.equal(privateDevices.messages[0].devices[0].label, "", "do not invent device names");

  const denied = harness("chatgpt.com", { reject: true });
  await denied.window.__GPT_WRAPPER_MIC_INVENTORY__.query("request-3");
  assert.equal(denied.messages[0].error, "NotAllowedError");
  assert.equal(denied.captured, 0);
  for (const [raw, counts] of [
    [[], { raw: 0, missingIds: 0, pseudo: 0, unnamed: 0 }],
    [[{ kind: "audioinput", deviceId: "communications", label: "" }],
      { raw: 1, missingIds: 0, pseudo: 1, unnamed: 1 }],
    [[{ kind: "audioinput", deviceId: "", label: "" }],
      { raw: 1, missingIds: 1, pseudo: 0, unnamed: 1 }],
  ]) {
    const tab = harness("chatgpt.com", { raw });
    await tab.window.__GPT_WRAPPER_MIC_INVENTORY__.query("raw");
    assert.deepEqual(tab.messages[0].counts, counts);
    assert.deepEqual(tab.messages[0].devices, []);
    assert.equal(tab.captured, 0);
  }
  assert.equal(result.counts.raw, 3);
  assert.equal(result.counts.pseudo, 1);
  assert.equal(privateDevices.messages[0].counts.unnamed, 2);

  for (const config of [
    { expectLive: true }, { expectLive: true, reject: true }, { expectLive: true, raw: [] },
  ]) {
    const tab = harness("chatgpt.com", config);
    const bridge = tab.window.__GPT_WRAPPER_MIC_INVENTORY__;
    // Production inventory captures the original method before the route wraps it.
    tab.mediaDevices.getUserMedia = () => { throw Error("probe must bypass Dictation routing"); };
    await bridge.requestAccess("allowed", "https://chatgpt.com");
    assert.equal(tab.captured, 1);
    assert.equal(tab.stopped, 2);
    if (config.reject) assert.equal(tab.messages[0].error, "NotAllowedError");
    else assert.equal(tab.messages[0].permission, "granted");
  }
  for (const captureError of ["NotAllowedError", "NotFoundError", "NotReadableError", "NotSupportedError"]) {
    const tab = harness("chatgpt.com", { captureError });
    await tab.window.__GPT_WRAPPER_MIC_INVENTORY__.requestAccess("error");
    assert.equal(tab.messages[0].error, captureError);
    assert.equal(tab.enumerated, 0);
  }

  const hidden = harness("chatgpt.com", { raw: [], permission: "denied" });
  await hidden.window.__GPT_WRAPPER_MIC_INVENTORY__.query("hidden");
  assert.equal(hidden.messages[0].permission, "denied");
  assert.equal(hidden.captured, 0);
  const active = harness("chatgpt.com", { leaseActive: true });
  await active.window.__GPT_WRAPPER_MIC_INVENTORY__.requestAccess("active-ptt");
  assert.equal(active.messages[0].error, "Busy");
  assert.equal(active.captured, 0);
  const otherOrigin = harness("claude.ai");
  await otherOrigin.window.__GPT_WRAPPER_MIC_INVENTORY__.requestAccess("stale", "https://chatgpt.com");
  assert.deepEqual(otherOrigin.messages, []);
  assert.equal(otherOrigin.captured, 0);
  assert.equal(harness("chatgpt.com", { iframe: true }).window.__GPT_WRAPPER_MIC_INVENTORY__, undefined);

  let grant;
  const delayed = harness("chatgpt.com", { pendingCapture: new Promise(resolve => { grant = resolve; }) });
  const bridge = delayed.window.__GPT_WRAPPER_MIC_INVENTORY__;
  const pending = bridge.requestAccess("late");
  assert.equal(bridge.accessPending(), true);
  await bridge.requestAccess("parallel");
  assert.equal(delayed.messages[0].error, "Busy");
  delayed.lifecycle.pagehide();
  grant();
  await pending;
  assert.equal(bridge.accessPending(), false);
  assert.equal(delayed.stopped, 2);
  assert.equal(delayed.enumerated, 0);
  assert.equal(delayed.messages.at(-1).error, "AbortError");

  let enumerated, started;
  const enumerationStarted = new Promise(resolve => { started = resolve; });
  const stuck = harness("chatgpt.com", {
    expectLive: true, onEnumerate: started,
    pendingEnumeration: new Promise(resolve => { enumerated = resolve; }),
  });
  const stoppedAccess = stuck.window.__GPT_WRAPPER_MIC_INVENTORY__;
  const untilEnumerated = stoppedAccess.requestAccess("stuck");
  await enumerationStarted;
  stoppedAccess.cancelAccess("stuck");
  assert.equal(stuck.stopped, 2, "timeout cancels live capture without waiting for enumeration");
  assert.equal(stuck.messages[0].error, "AbortError");
  enumerated();
  await untilEnumerated;
  assert.equal(stuck.stopped, 2, "release tracks once");

  const mac = harness("chatgpt.com", { token: "host-only" });
  const nativeBridge = mac.window.__GPT_WRAPPER_MIC_INVENTORY__;
  await nativeBridge.requestAccess("forged", "https://chatgpt.com");
  assert.equal(mac.captured, 0);
  assert.equal(Object.isFrozen(nativeBridge), true);
  await nativeBridge.requestAccess("native", "https://chatgpt.com", "host-only");
  assert.equal(mac.captured, 1);

  console.log("Microphone inventory tests passed (trusted origin, device filtering, privacy, idempotence, no capture)");
})().catch(error => { console.error(error); process.exitCode = 1; });
