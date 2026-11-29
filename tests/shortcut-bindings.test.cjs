const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const { stripTypeScriptTypes } = require("node:module");
const load = () => import(`data:text/javascript;base64,${Buffer.from(stripTypeScriptTypes(
  fs.readFileSync(path.join(__dirname, "../settings/src/shortcutBindings.ts"), "utf8"))).toString("base64")}`);
const defaults = () => ({ ptt: ["Ctrl+Digit0"], submit: ["Ctrl+Period"],
  switchTabs: ["Ctrl+Shift+Equal"], closeTab: ["Ctrl+Minus"], hideToTray: ["Ctrl+Shift+Minus"] });

test("custom wins over a retained new default, in either action order", async () => {
  const { bindingConflict, overriddenBy } = await load();
  const d = defaults(), s = defaults();
  s.ptt = ["Ctrl+Minus"];
  assert.equal(bindingConflict(s, d), false);
  assert.equal(overriddenBy(s, d, "closeTab", "Ctrl+Minus"), "ptt");
  assert.equal(overriddenBy(s, d, "ptt", "Ctrl+Minus"), undefined);
  s.hideToTray = ["Ctrl+Period"];
  assert.equal(bindingConflict(s, d), false);
  assert.equal(overriddenBy(s, d, "submit", "Ctrl+Period"), "hideToTray");
});
test("custom/custom and same-action duplicates are rejected; reset clears overrides", async () => {
  const { bindingConflict, overriddenBy } = await load();
  const d = defaults(), s = defaults();
  s.ptt = ["Alt+KeyA"]; s.submit = ["Alt+KeyA"];
  assert.equal(bindingConflict(s, d), true);
  s.submit = ["Ctrl+Period", "Ctrl+Period"];
  assert.equal(bindingConflict(s, d), true);
  assert.equal(bindingConflict(d, d), false);
  assert.equal(overriddenBy(d, d, "closeTab", "Ctrl+Minus"), undefined);
});
test("existing symbolic alias reports the same override", async () => {
  const { bindingConflict, overriddenBy } = await load();
  const d = defaults(), s = defaults();
  s.switchTabs.push("Ctrl+-");
  assert.equal(bindingConflict(s, d), false);
  assert.equal(overriddenBy(s, d, "closeTab", "Ctrl+Minus"), "switchTabs");
});
