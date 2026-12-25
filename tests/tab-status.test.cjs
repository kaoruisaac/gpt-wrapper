const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const script = fs.readFileSync(path.join(__dirname, "../src-tauri/src/chatgpt_adapter.js"), "utf8");

function harness(channel = true) {
  const labels = [];
  const sent = [];
  const timers = [];
  let geometry = 0, queries = 0;
  let observe;
  let fail = false;
  const button = (control) => {
    const { label, disabled = false, ariaDisabled = null, visible = true } =
      typeof control === "string" ? { label: control } : control;
    return {
      disabled,
      getAttribute: (name) => name === "aria-label" ? label
        : name === "aria-disabled" ? ariaDisabled : null,
      getBoundingClientRect() { geometry++; return { width: visible ? 10 : 0, height: visible ? 10 : 0 }; },
    };
  };
  const document = {
    readyState: "complete",
    documentElement: {},
    addEventListener: () => {},
    querySelector: () => null,
    querySelectorAll(selector) { queries++; return selector.startsWith("button") ? labels.map(button) : []; },
  };
  const webview = { postMessage(value) { if (fail) throw new Error("delivery failed"); sent.push(value); } };
  const window = {
    chrome: channel ? { webview } : undefined,
    addEventListener: () => {},
  };
  window.top = window;
  class MutationObserver {
    constructor(callback) { observe = callback; }
    observe() {}
    disconnect() {}
  }
  vm.runInNewContext(script, {
    window, document, MutationObserver, location: { protocol: "https:", hostname: "chatgpt.com" },
    setTimeout: (callback) => { timers.push(callback); return timers.length; },
    clearTimeout: () => {},
    console: { debug: () => {} },
  });
  return {
    labels, sent, window, counts: () => ({ geometry, queries }),
    setFail: (value) => { fail = value; },
    change(...next) {
      labels.splice(0, labels.length, ...next);
      observe();
      timers.shift()();
    },
  };
}

const h = harness();
assert.deepEqual(JSON.parse(h.sent[0]), { kind: "gpt-wrapper-tab-status", status: "fallback" });
assert.equal(typeof h.sent[0], "string");
h.change("Start Voice");
h.change("Send", "Start Voice");
h.change("Stop", "Send", "Start Voice");
h.change("Stop", "Send", "Start Voice");
h.change("停止", "傳送", "開始語音對話");
h.change("傳送", "開始語音對話");
h.change("開始語音對話");
assert.deepEqual(h.sent.map((raw) => JSON.parse(raw).status), [
  "fallback", "voice", "send", "working", "send", "voice",
]);
h.window.__GPT_WRAPPER__.reportStatus();
assert.equal(JSON.parse(h.sent.at(-1)).status, "voice");
assert.equal(h.sent.length, 7);

// Dictation is also a Voice tab status, but Send and Working retain priority.
const dictation = harness();
dictation.change("聽寫");
dictation.change("傳送", "聽寫");
dictation.change("停止", "傳送", "聽寫");
dictation.change("聽寫");
dictation.change();
assert.deepEqual(dictation.sent.map((raw) => JSON.parse(raw).status), [
  "fallback", "voice", "send", "working", "voice", "fallback",
]);

// Dot may keep a visible Send control while the composer is empty.
// Only an enabled control can mark the tab Send (blue).
const dot = harness();
const ariaDisabledSend = { label: "傳送", ariaDisabled: "true" };
const nativeDisabledSend = { label: "Send", disabled: true };
dot.change(ariaDisabledSend, "聽寫");
dot.change({ label: "傳送", ariaDisabled: "false" }, "聽寫");
dot.change(nativeDisabledSend, "Start Voice");
dot.change(nativeDisabledSend);
dot.change({ label: "Send", visible: false }, "Start Voice");
dot.change("Send", "Start Voice");
dot.change("Stop", "Send", "Start Voice");
dot.change(ariaDisabledSend, "聽寫");
assert.deepEqual(dot.sent.map((raw) => JSON.parse(raw).status), [
  "fallback", "voice", "send", "voice", "fallback", "voice", "send", "working", "voice",
]);

// The Tab indicator recognizes the same fallback labels as Explicit Submit.
for (const label of ["傳送訊息", "Send message", "Send prompt"]) {
  const fallback = harness();
  fallback.change({ label, ariaDisabled: "true" }, "聽寫");
  fallback.change({ label, ariaDisabled: "false" }, "聽寫");
  fallback.change({ label, disabled: true }, "聽寫");
  assert.deepEqual(fallback.sent.map((raw) => JSON.parse(raw).status), [
    "fallback", "voice", "send", "voice",
  ]);
}

const missing = harness(false);
assert.equal(missing.sent.length, 0);
missing.window.chrome = { webview: { postMessage: (raw) => missing.sent.push(raw) } };
missing.change("Start Voice");
assert.equal(JSON.parse(missing.sent[0]).status, "voice");

const retry = harness();
retry.setFail(true);
retry.change("Send");
retry.setFail(false);
retry.change("Send");
assert.deepEqual(retry.sent.map((raw) => JSON.parse(raw).status), ["fallback", "send"]);

// One invocation-local snapshot. Unrelated buttons must never force layout.
const large = harness();
const before = large.counts();
const unrelated = Array.from({ length: 200 }, (_, i) => "action-" + i);
large.change(...unrelated);
assert.equal(large.counts().geometry - before.geometry, 0);
assert.equal(large.counts().queries - before.queries, 1);
large.change(...unrelated, { label: "Send", visible: false }, " Send prompt ");
large.change(...unrelated, { label: "Send", disabled: true }, "Send prompt", "聽寫");
large.change(...unrelated, "Stop");
assert.deepEqual(large.sent.map((raw) => JSON.parse(raw).status), ["fallback", "send", "voice", "working"]);
console.log("tab status adapter tests passed");
