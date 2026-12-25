#!/usr/bin/env node
// One file per app process. Only read the numeric, opt-in timing records.
const fs = require("node:fs");
const readline = require("node:readline");

function percentiles(values) {
  const sorted = [...values].sort((a, b) => a - b);
  const nearest = p => sorted[Math.ceil(sorted.length * p) - 1] ?? null;
  return { n: sorted.length, p50: nearest(0.5), p95: nearest(0.95) };
}

const stages = {
  queue: ["Advertisement", "Connecting"],
  open: ["Connecting", "DeviceOpen"],
  discovery: ["DeviceOpen", "Characteristics"],
  services: ["DeviceOpen", "Service"],
  characteristics: ["Service", "Characteristics"],
  subscribeControl: ["Characteristics", "ControlSubscribed"],
  subscribeAudio: ["ControlSubscribed", "AudioSubscribed"],
  session: ["AudioSubscribed", "SessionActive"],
  firstControl: ["SessionActive", "ControlFrame"],
  auth: ["ControlFrame", "Authenticated"],
  proofToReady: ["Authenticated", "Ready"],
};

async function summarize(sources) {
  const scans = { match: [], miss: [], error: [] };
  const groups = {};
  const setup = {}, payloads = [];
  for (const source of sources) {
    const active = new Map();
    for await (const line of source) {
      const payload = line.match(/\[ble-payload\] generation=\d+ att_payload=(\d+)/);
      if (payload) payloads.push(Number(payload[1]));
      const op = line.match(/\[ble-setup\] stage=(scan|queue|open|handshake) ok=(true|false) elapsed_ms=(\d+)/);
      if (op) (setup[op[1] + (op[2] === "true" ? "Ok" : "Failed")] ??= []).push(Number(op[3]));
      const scan = line.match(/\[ble-scan\] outcome=(match|miss|error) elapsed_ms=(\d+)/);
      if (scan) scans[scan[1]].push(Number(scan[2]));
      const row = line.match(/\[ble-timing\] kind=(initial|pairing|reconnect) generation=(\d+) attempt=(\d+) event=(\w+) scan_ms=(\d+) total_ms=(\d+)/);
      if (!row) continue;
      const [, kind, generation, , event, scanMs, totalMs] = row;
      const group = groups[kind] ??= { attempts: 0, ready: 0, failed: 0, lost: 0, samples: {} };
      if (event === "Advertisement") {
        active.set(generation, new Map());
        group.attempts++;
      }
      const events = active.get(generation);
      if (!events || events.has(event)) continue;
      events.set(event, Number(scanMs));
      if (event === "Failed" || event === "Lost") {
        if (event === "Failed") group.failed++;
        else group.lost++;
        active.delete(generation);
      }
      if (event !== "Ready") continue;
      group.ready++;
      const sample = (name, value) => (group.samples[name] ??= []).push(value);
      sample("total", Number(totalMs));
      sample("successfulAttempt", Number(scanMs));
      sample("priorWaitAndRetries", Number(totalMs) - Number(scanMs));
      sample("scan", events.get("Advertisement"));
      for (const [stage, [a, b]] of Object.entries(stages)) {
        if (events.has(a) && events.has(b)) sample(stage, events.get(b) - events.get(a));
      }
    }
  }
  const stats = values => Object.fromEntries(
    Object.entries(values).map(([key, list]) => [key, percentiles(list)])
  );
  for (const group of Object.values(groups)) {
    group.incomplete = group.attempts - group.ready - group.failed;
    group.readyMs = stats(group.samples);
    delete group.samples;
  }
  return { setupMs: stats(setup), scanMs: stats(scans), attPayloadBytes: percentiles(payloads), groups };
}

module.exports = { summarize, percentiles };
if (require.main === module) {
  const paths = process.argv.slice(2);
  function* sources() {
    for (const path of paths.length ? paths : [null]) {
      const input = path ? fs.createReadStream(path) : process.stdin;
      yield readline.createInterface({ input, crlfDelay: Infinity });
    }
  }
  summarize(sources()).then(result => console.log(JSON.stringify(result, null, 2)))
    .catch(error => { console.error(error.message); process.exitCode = 1; });
}
