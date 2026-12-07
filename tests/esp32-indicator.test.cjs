const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const { stripTypeScriptTypes } = require("node:module");
const read = file => fs.readFileSync(path.join(__dirname, "..", file), "utf8");
const load = file => import(`data:text/javascript;base64,${Buffer.from(stripTypeScriptTypes(read(file))).toString("base64")}`);
const deferred = () => { let resolve, reject; const promise = new Promise((yes, no) => { resolve = yes; reject = no; }); return { promise, resolve, reject }; };
const state = (revision, status = "online", transport = "wifi") => ({ revision, status, transport });

test("all states include accessible status and Devices action, with optional transport", async () => {
  const { indicatorLabel, UNKNOWN_INDICATOR } = await load("tab-bar/src/indicator.ts");
  assert.equal(UNKNOWN_INDICATOR.status, "unknown");
  for (const [status, text] of Object.entries({ unknown: "正在取得狀態", inactive: "未啟用裝置", offline: "未連線", audio_unready: "虛擬麥克風未就緒", online: "已連線" })) {
    for (const transport of [null, "wifi", "ble"]) {
      const label = indicatorLabel(state(0, status, transport));
      assert(label.includes(text));
      assert(label.includes("點擊開啟 Devices 設定"));
      assert.equal(label.includes("Wi-Fi"), transport === "wifi");
      assert.equal(label.includes("BLE"), transport === "ble");
    }
  }
  assert.match(indicatorLabel(UNKNOWN_INDICATOR, true), /狀態無法取得/);
});

test("new event wins over initial snapshot and stale/duplicate events", async () => {
  const { indicatorSync } = await load("tab-bar/src/indicator.ts");
  const initial = deferred(), updates = [];
  const sync = indicatorSync(() => initial.promise, value => updates.push(value), () => assert.fail("unexpected failure"));
  const started = sync.start();
  sync.accept(state(4, "offline"));
  initial.resolve(state(1));
  await started;
  sync.accept(state(3)); sync.accept(state(4));
  assert.deepEqual(updates, [state(4, "offline")]);
  sync.accept(state(5, "audio_unready", "ble"));
  assert.deepEqual(updates.at(-1), state(5, "audio_unready", "ble"));
});

test("snapshot first, then rapid selection/reconnection updates, all use independent revisions", async () => {
  const { indicatorSync } = await load("tab-bar/src/indicator.ts");
  const updates = [];
  const sync = indicatorSync(async () => state(0, "inactive", null), value => updates.push(value), () => {});
  await sync.start();
  for (const [revision, status] of [[1, "offline"], [2, "online"], [3, "inactive"], [4, "offline"], [5, "online"]]) sync.accept(state(revision, status));
  assert.deepEqual(updates.map(s => s.status), ["inactive", "offline", "online", "inactive", "offline", "online"]);
});

test("backend unknown after initialization is unavailable rather than perpetual loading", async () => {
  const { indicatorSync } = await load("tab-bar/src/indicator.ts");
  const updates = [];
  const sync = indicatorSync(async () => state(0, "unknown", null), (value, unavailable) => updates.push(unavailable), () => {});
  await sync.start();
  sync.accept(state(1, "online"));
  sync.accept(state(2, "unknown", null));
  assert.deepEqual(updates, [false, false, true]);
});

test("IPC failure fails closed from green and recovery requires a newer event", async () => {
  const { indicatorSync } = await load("tab-bar/src/indicator.ts");
  const initial = deferred(), updates = []; let reports = 0;
  const sync = indicatorSync(() => initial.promise, (value, unavailable) => updates.push([value.status, unavailable]), () => reports++);
  const started = sync.start();
  sync.accept(state(7)); initial.reject(new Error("secret backend details")); await started;
  assert.deepEqual(updates, [["online", false], ["unknown", true]]);
  assert.equal(reports, 1);
  sync.accept(state(6)); assert.equal(updates.length, 2);
  sync.accept(state(8)); assert.deepEqual(updates.at(-1), ["online", false]);
});

test("cleanup ignores pending initial IPC, late events and failures; remount synchronizes again", async () => {
  const { indicatorSync } = await load("tab-bar/src/indicator.ts");
  for (const fail of [false, true]) {
    const initial = deferred();
    const sync = indicatorSync(() => initial.promise, () => assert.fail("disposed update"), () => assert.fail("disposed error"));
    const started = sync.start(); sync.dispose(); sync.accept(state(2));
    if (fail) initial.reject(new Error("gone")); else initial.resolve(state(1));
    await started;
  }
  const updates = [];
  await indicatorSync(async () => state(10), value => updates.push(value), () => {}).start();
  assert.deepEqual(updates, [state(10)]);
});

test("Settings consumes only allowlisted Devices requests, ignores stale and empty responses", async () => {
  const { settingsNavigation } = await load("settings/src/navigation.ts");
  const pages = [], n = settingsNavigation(page => pages.push(page));
  n.accept({ revision: 0, target: null }); // Tray cold start remains General.
  n.accept({ revision: 3, target: null }); // A second take overtakes the first.
  n.accept({ revision: 3, target: "devices" });
  n.accept({ revision: 3, target: "devices" });
  n.accept({ revision: 2, target: "devices" });
  for (const target of ["general", "javascript:alert(1)", "https://example.com", "bookmarks"]) n.accept({ revision: 99, target });
  assert.deepEqual(pages, ["devices"]);
  n.accept({ revision: 4, target: "devices" });
  n.dispose(); n.accept({ revision: 5, target: "devices" });
  assert.deepEqual(pages, ["devices", "devices"]);
});

test("actual indicator button renders all colors as enabled, labeled native buttons and retries errors", async () => {
  const { build } = await import("vite");
  const solid = (await import("vite-plugin-solid")).default;
  const bundle = await build({ configFile: false, logLevel: "silent", plugins: [solid({ ssr: true })], ssr: { noExternal: true },
    build: { ssr: path.join(__dirname, "../tab-bar/src/Esp32Indicator.tsx"), write: false, minify: false } });
  const component = await import(`data:text/javascript;base64,${Buffer.from(bundle.output.find(x => x.type === "chunk").code).toString("base64")}`);
  const { renderToString } = require("solid-js/web");
  for (const status of ["unknown", "inactive", "offline", "audio_unready", "online"]) {
    const html = renderToString(() => component.default({ snapshot: state(1, status), unavailable: false, open: async () => {}, notice() {} }));
    assert.match(html, /<button[^>]*type="button"/);
    assert.match(html, /aria-label="ESP32/);
    assert.match(html, /title="ESP32/);
    assert.match(html, /點擊開啟 Devices 設定/);
    assert(html.includes(`data-status="${status}"`));
    assert(!html.includes("disabled"));
  }
  let calls = 0; const errors = [];
  const open = async () => { if (++calls === 1) throw new Error("private info"); };
  await component.openDevicesSettings(open, message => errors.push(message));
  await component.openDevicesSettings(open, message => errors.push(message));
  assert.equal(calls, 2); assert.equal(errors.length, 1);
  assert.match(errors[0], /請再試一次/); assert(!errors[0].includes("private info"));
});

test("integration keeps host-only commands, existing Settings guards and targeted delivery", () => {
  const rust = read("src-tauri/src/main.rs"), devices = read("src-tauri/src/devices/mod.rs"), unsupported = read("src-tauri/src/devices_unsupported.rs");
  for (const source of [devices, unsupported]) {
    assert.match(source, /fn get_esp32_indicator_status[\s\S]*?crate::ensure_host_webview\(&webview\)\?/);
    for (const command of ["devices_snapshot", "devices_action", "devices_wifi"]) {
      const start = source.indexOf(`fn ${command}(`);
      const end = source.indexOf("\n}", start);
      assert(source.slice(start, end).includes("crate::ensure_settings_webview(&webview)?"), command);
    }
  }
  assert.match(rust, /fn ensure_host_webview[\s\S]*?ensure_ui_caller\(webview.label\(\), HOST_WEBVIEW_LABEL/);
  assert.match(rust, /fn ensure_settings_webview[\s\S]*?ensure_ui_caller\(webview.label\(\), SETTINGS_WINDOW_LABEL/);
  assert.match(rust, /fn open_devices_settings[\s\S]*?ensure_host_webview\(&webview\)\?/);
  assert.match(rust, /fn take_settings_navigation[\s\S]*?ensure_settings_webview\(&webview\)\?/);
  assert.match(devices, /app.get_webview\(crate::HOST_WEBVIEW_LABEL\)/);
  assert.match(devices, /c.update\(display.0, display.1, display.2\)/);
  assert.match(devices, /if let Some\(update\) = update/);
  assert.doesNotMatch(devices, /\.emit\(/); // No global event broadcast.
  assert.match(rust, /let _opening = state.opening.lock\(\)/);
  assert.match(rust, /spawn_blocking\(move \|\|/);
});

test("mount installs callback before snapshot, disposes on cleanup, and status cannot reorder tabs", () => {
  const source = read("tab-bar/src/main.tsx");
  assert(source.indexOf("window.__GPT_WRAPPER_TAB_HOST__ = hostApi") < source.indexOf("void sync.start()"));
  assert.match(source, /onCleanup\(\(\) => \{\s*sync.dispose\(\)/);
  assert.match(source, /delete window.__GPT_WRAPPER_TAB_HOST__/);
  assert.match(source, /\(value, unavailable\) => \{ setIndicator\(value\); setIndicatorUnavailable\(unavailable\); \}/);
  assert(source.indexOf("<Esp32Indicator") < source.indexOf('class="gpt-wrapper-provider-switcher"'));
  assert(source.indexOf("<Esp32Indicator") < source.indexOf('class="gpt-wrapper-tabs"'));
  assert.doesNotMatch(read("tab-bar/src/indicator.ts"), /setInterval|setTimeout|fetch\(/);
  const css = read("tab-bar/src/styles.css");
  assert.match(css, /\.gpt-wrapper-esp32-indicator\s*\{[^}]*flex: 0 0 30px/);
  assert.match(css, /\.gpt-wrapper-esp32-indicator:focus-visible/);
  for (const color of ["#9ca3af", "#ef4444", "#eab308", "#22c55e"]) assert(css.includes(color));
  const settings = read("settings/src/main.tsx");
  assert(settings.indexOf("window.__GPT_WRAPPER_SETTINGS__ = api") < settings.indexOf("void navigate()"));
  assert.match(settings, /visibility: navigationReady\(\) \? "visible" : "hidden"/);
  assert.match(settings, /navigation.dispose\(\)/);
  assert(!settings.includes("<Show")); // Keep existing Settings panels mounted.
});
