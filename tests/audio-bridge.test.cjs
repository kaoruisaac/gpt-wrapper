const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const { stripTypeScriptTypes } = require("node:module");
const load = () => import(`data:text/javascript;base64,${Buffer.from(stripTypeScriptTypes(
  fs.readFileSync(path.join(__dirname, "../settings/src/audioBridge.ts"), "utf8"))).toString("base64")}`);
const snapshot = (platform, status, reason = null) => ({ revision: 12, audio: status === "ready" ? "Ready" : "Starting", audioBridge: {
  platform, driver: platform === "macos" ? "blackhole-2ch" : "vb-cable", status, reason,
} });

test("backend metadata controls both platforms × four states and all shared wording", async () => {
  const { audioBridgeView } = await load();
  for (const platform of ["windows", "macos"]) for (const status of ["checking", "not_installed", "ready", "error"]) {
    const view = audioBridgeView(snapshot(platform, status, status === "error" ? "unknown_reason" : null).audioBridge);
    assert.equal(view.status, status);
    assert.equal(view.showDownload, ["not_installed", "error"].includes(status));
    assert.equal(view.showBrew, platform === "macos" && status === "not_installed");
    assert.equal(view.url, platform === "macos" ? "https://existential.audio/blackhole/" : "https://vb-audio.com/Cable/");
    assert(!JSON.stringify(view).includes(platform === "macos" ? "VB-CABLE" : "BlackHole"));
    assert.match(view.footer, /不會變更系統預設/);
    assert.match(view.pairing, status === "ready" ? /Audio Ready/ : /已配對.*尚未就緒/);
  }
});

test("missing metadata, IPC failure and unknown platforms never become Windows or ready", async () => {
  const { audioBridgeView: view } = await load();
  assert.equal(view().status, "checking");
  assert.equal(view(undefined, false, true).status, "error");
  for (const metadata of [{ platform: "linux", driver: null, status: "ready" }, { platform: "unsupported", driver: null, status: "error" }, { platform: "macos", driver: "vb-cable", status: "ready" }]) {
    assert.equal(view(metadata).status, "error");
    assert.equal(view(metadata).showDownload, metadata.platform === "macos");
    assert.equal(view(metadata).showBrew, false);
  }
});

test("recheck pending, backend completion and failure do not reuse old Ready", async () => {
  const { audioBridgeView: view } = await load();
  const old = snapshot("macos", "ready");
  assert.equal(view(old.audioBridge, true).status, "checking");
  assert.equal(view(snapshot("macos", "checking").audioBridge).status, "checking");
  assert.equal(view(snapshot("macos", "not_installed").audioBridge).status, "not_installed");
  assert.equal(view(old.audioBridge, false, true).status, "error");
  assert.equal(view(snapshot("macos", "ready").audioBridge).status, "ready");
});

test("error reasons offer actionable recovery and retain unknown diagnostics", async () => {
  const { audioBridgeView: view } = await load();
  for (const [reason, hint] of [["blackhole_ambiguous", /重複/], ["cable_input_missing", /不完整/], ["blackhole_loopback_incomplete", /不完整/], ["endpoint_changed", /移除或變更/], ["48khz_unavailable", /48 kHz/], ["format_failed", /48 kHz/], ["callback_stalled", /輸出/], ["worker_failed", /讀取/], ["enumeration_failed", /讀取/], ["future_error", /重新檢查/]]) {
    const result = view(snapshot("macos", "error", reason).audioBridge);
    assert.equal(result.status, "error"); assert.equal(result.reason, reason); assert.match(result.hint, hint);
  }
});

test("brew copy has success/failure feedback and keeps a selectable command", async () => {
  const { copyBrew, BREW_COMMAND } = await load();
  assert.equal(BREW_COMMAND, "brew install --cask blackhole-2ch");
  let copied;
  assert.match(await copyBrew(async text => { copied = text; }), /已複製/);
  assert.equal(copied, BREW_COMMAND);
  assert.match(await copyBrew(async () => { throw new Error("denied"); }), /失敗.*手動/);
});

test("actual Audio Bridge component renders status, CTA, optional Homebrew and Submit guidance", async () => {
  const { build } = await import("vite");
  const solid = (await import("vite-plugin-solid")).default;
  const { audioBridgeView } = await load();
  const bundle = await build({ configFile: false, logLevel: "silent", plugins: [solid({ ssr: true })], ssr: { noExternal: true },
    build: { ssr: path.join(__dirname, "../settings/src/AudioBridgePanel.tsx"), write: false, minify: false } });
  const component = await import(`data:text/javascript;base64,${Buffer.from(bundle.output.find(x => x.type === "chunk").code).toString("base64")}`);
  const { renderToString } = require("solid-js/web");
  for (const platform of ["windows", "macos"]) for (const status of ["checking", "not_installed", "ready", "error"]) {
    const view = audioBridgeView(snapshot(platform, status).audioBridge);
    const html = renderToString(() => component.default({ view, retryDisabled: status === "checking", copyMessage: "", onRetry() {}, onCopy() {}, onDownload() {} }));
    assert(html.includes(view.title));
    assert.equal(html.includes("官方下載頁"), view.showDownload);
    assert.equal(html.includes("brew install --cask blackhole-2ch"), view.showBrew);
    assert.equal(html.includes("獨立 Submit"), status !== "ready");
    assert(!html.includes(platform === "macos" ? "VB-CABLE" : "BlackHole"));
  }
});
