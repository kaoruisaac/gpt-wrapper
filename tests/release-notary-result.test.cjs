const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { spawnSync } = require("node:child_process");
const { assertAccepted, submissionId } = require("../scripts/release/notary-result.cjs");

const script = path.resolve(__dirname, "../scripts/release/notary-result.cjs");
const ID = "2efe2717-52ef-43a5-96dc-0797e4ca1041";

test("only an Accepted notarization result passes", () => {
  assert.deepEqual(assertAccepted(JSON.stringify({ id: ID, status: "Accepted", message: "Processing complete" })), {
    id: ID,
    status: "Accepted",
  });
  for (const status of ["Invalid", "Rejected", "In Progress", "accepted", undefined]) {
    assert.throws(() => assertAccepted(JSON.stringify({ id: ID, status })), /not accepted/, String(status));
  }
  assert.throws(() => assertAccepted(""), /did not produce a JSON result/);
  assert.throws(() => assertAccepted("Error: HTTP status code: 401"), /did not produce a JSON result/);
  assert.throws(() => assertAccepted("[]"), /not a JSON object/);
});

test("submission id is extracted only when well formed", () => {
  assert.equal(submissionId(JSON.stringify({ id: ID, status: "Invalid" })), ID);
  assert.equal(submissionId(JSON.stringify({ id: "../../etc", status: "Invalid" })), "");
  assert.equal(submissionId("not json"), "");
});

test("CLI exit status follows the notarization status", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "gpt-wrapper-notary-"));
  const accepted = path.join(dir, "accepted.json");
  const invalid = path.join(dir, "invalid.json");
  fs.writeFileSync(accepted, JSON.stringify({ id: ID, status: "Accepted" }));
  fs.writeFileSync(invalid, JSON.stringify({ id: ID, status: "Invalid", message: "Processing complete" }));
  assert.equal(spawnSync(process.execPath, [script, accepted]).status, 0);
  const rejected = spawnSync(process.execPath, [script, invalid], { encoding: "utf8" });
  assert.equal(rejected.status, 1);
  assert.match(rejected.stderr, /status "Invalid"/);
  assert.equal(spawnSync(process.execPath, [script, path.join(dir, "missing.json")]).status, 1);
  assert.equal(spawnSync(process.execPath, [script, "--print-id", invalid], { encoding: "utf8" }).stdout.trim(), ID);
});
