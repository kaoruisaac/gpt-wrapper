const assert = require("node:assert/strict");
const { test } = require("node:test");
const { summarize, percentiles } = require("../scripts/ble-timing.cjs");

test("nearest-rank P50/P95, no extrapolation for missing samples", () => {
  assert.deepEqual(percentiles([]), { n: 0, p50: null, p95: null });
  assert.deepEqual(percentiles(Array.from({length: 100}, (_, i) => 100 - i)),
    { n: 100, p50: 50, p95: 95 });
});

test("BLE timing isolates processes, attempts, scan failures and incomplete windows", async () => {
  const row = (generation, event, ms, prior = 0, kind = "reconnect") =>
    `[ble-timing] kind=${kind} generation=${generation} attempt=1 event=${event} scan_ms=${ms} total_ms=${ms + prior}`;
  const data = await summarize([
    ["[ble-setup] stage=handshake ok=false elapsed_ms=204",
     "[ble-payload] generation=2 att_payload=182",
     "[ble-scan] outcome=miss elapsed_ms=5001 targeted=true", "noise",
     row(1, "Advertisement", 100), row(1, "Failed", 300),
     row(2, "Advertisement", 70, 5300), row(3, "Advertisement", 5),
     row(2, "Connecting", 78, 5300), row(2, "DeviceOpen", 200, 5300),
     row(2, "Ready", 350, 5300), row(2, "Ready", 360, 5300), row(2, "Lost", 420)],
    [row(3, "Ready", 99), row(1, "Advertisement", 55, 0, "pairing"), row(1, "Ready", 200, 0, "pairing")],
  ]);
  assert.equal(data.setupMs.handshakeFailed.p50, 204);
  assert.equal(data.attPayloadBytes.p95, 182);
  assert.equal(data.scanMs.miss.p50, 5001);
  const g = data.groups.reconnect;
  assert.deepEqual([g.attempts, g.ready, g.failed, g.lost, g.incomplete], [3, 1, 1, 1, 1]);
  assert.equal(g.readyMs.total.p95, 5650);
  assert.equal(g.readyMs.open.p50, 122);
  assert.equal(g.readyMs.priorWaitAndRetries.p50, 5300);
  assert.equal(g.readyMs.queue.p50, 8);
  assert.equal(data.groups.pairing.readyMs.total.p95, 200);
});
