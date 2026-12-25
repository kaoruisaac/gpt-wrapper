const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const path = require("node:path");
const script = fs.readFileSync(path.join(__dirname, "../src/chatgpt_adapter.js"), "utf8");

function harness(sendLabel = "Send") {
  let now = 0;
  let nextTimer = 0;
  const timers = new Map();
  const queries = [];
  let present = true;
  const send = {
    label: sendLabel, disabled: false, ariaDisabled: null,
    isConnected: true, visible: true, clicks: 0,
    getAttribute(name) {
      return name === "aria-label" ? this.label : name === "aria-disabled" ? this.ariaDisabled : null;
    },
    getBoundingClientRect() { return { width: this.visible ? 20 : 0, height: this.visible ? 20 : 0 }; },
    click() { this.clicks++; },
  };
  const document = {
    readyState: "loading",
    querySelector(selector) { queries.push(selector); return null; },
    querySelectorAll(selector) { return present && selector === "button[aria-label]" ? [send] : []; },
    addEventListener() {},
  };
  const window = { addEventListener() {} };
  window.top = window;
  vm.runInNewContext(script, {
    window, document, location: { protocol: "https:", hostname: "chatgpt.com" },
    console: { info() {}, warn() {}, debug() {}, error() {} },
    Date: class extends Date { static now() { return now; } },
    setInterval(callback, delay) { const id = ++nextTimer; timers.set(id, { callback, delay, due: now + delay }); return id; },
    clearInterval(id) { timers.delete(id); },
  });
  return {
    api: window.__GPT_WRAPPER__, send, queries,
    setPresent(value) { present = value; },
    advance(ms) {
      const end = now + ms;
      while (true) {
        const due = [...timers.entries()].filter(([, timer]) => timer.due <= end)
          .sort((a, b) => a[1].due - b[1].due)[0];
        if (!due) break;
        now = due[1].due;
        if (timers.has(due[0])) {
          due[1].due += due[1].delay;
          due[1].callback();
        }
      }
      now = end;
    },
  };
}

// The site's enabled Send control is the source of truth. No composer,
// text length, transcription test ID or settling delay is required.
for (const label of ["傳送", "Send", "傳送訊息", "Send message", "Send prompt"]) {
  const h = harness(label);
  assert.equal(h.api.requestExplicitSend(), "requested");
  assert.equal(h.send.clicks, 1, label + ": enabled Send clicks immediately without a composer");
  assert.deepEqual(h.queries, [], "Submit does not query a composer or transcription indicator");
  h.advance(16000);
  assert.equal(h.send.clicks, 1, "a request clicks only once");
  assert.equal(h.api.requestExplicitSend(), "requested");
  assert.equal(h.send.clicks, 2, "a distinct new user request needs no composer-change evidence");
}

// Pending requests coalesce; the native or ARIA disabled control must not click.
for (const property of ["disabled", "ariaDisabled", "visible", "isConnected"]) {
  const h = harness();
  h.send[property] = property === "ariaDisabled" ? "true" : property === "disabled";
  assert.equal(h.api.requestExplicitSend(), "requested");
  assert.equal(h.api.requestExplicitSend(), "already-pending");
  h.advance(1000);
  assert.equal(h.send.clicks, 0);
  h.send[property] = property === "ariaDisabled" ? "false" : property !== "disabled";
  h.advance(100);
  assert.equal(h.send.clicks, 1, "click as soon as control becomes ready: " + property);
  h.advance(16000);
  assert.equal(h.send.clicks, 1);
}

{
  const h = harness("Stop");
  h.api.requestExplicitSend();
  h.advance(16000);
  assert.equal(h.send.clicks, 0, "never click an unrelated control");
  h.send.label = "Send";
  h.advance(1000);
  assert.equal(h.send.clicks, 0, "expired requests never linger");
  h.api.requestExplicitSend();
  assert.equal(h.send.clicks, 1, "new explicit request still works");
}

{
  const h = harness();
  h.setPresent(false);
  h.api.requestExplicitSend();
  h.advance(15000);
  h.setPresent(true);
  h.advance(100);
  assert.equal(h.send.clicks, 0, "missing Send times out without a late click");
}

{
  const h = harness();
  h.send.disabled = true;
  h.api.requestExplicitSend();
  h.api.cancelExplicitSend();
  h.send.disabled = false;
  h.advance(16000);
  assert.equal(h.send.clicks, 0, "disconnect/navigation cancellation clears pending send");
}

{
  const h = harness();
  h.api.prepareStart();
  h.api.requestExplicitSend();
  h.advance(1000);
  assert.equal(h.send.clicks, 0, "PTT is still held");
  h.api.finishPttSegment();
  h.advance(100);
  assert.equal(h.send.clicks, 1, "after Finish no text or settle gate remains");
}

{
  const h = harness();
  h.send.disabled = true;
  h.api.requestExplicitSend();
  h.api.prepareStart();
  h.send.disabled = false;
  h.advance(1000);
  assert.equal(h.send.clicks, 0, "new active PTT keeps pending request from sending mid-segment");
  h.api.finishPttSegment();
  h.advance(100);
  assert.equal(h.send.clicks, 1);
}

{
  const h = harness();
  h.api.prepareStart();
  h.api.finishPttSegment();
  h.advance(16000);
  assert.equal(h.send.clicks, 0, "PTT Finish alone never submits when auto-submit is off");
  h.api.requestExplicitSend();
  assert.equal(h.send.clicks, 1, "explicit or auto-submit request uses the same path");
}

{
  const h = harness();
  h.api.prepareStart();
  h.api.requestExplicitSend();
  h.api.finishPttSegment(true);
  h.advance(16000);
  assert.equal(h.send.clicks, 0, "native send-on-finish cancels the queued duplicate");
}

console.log("chatgpt_adapter button-only explicit-send and unified PTT tests passed");
