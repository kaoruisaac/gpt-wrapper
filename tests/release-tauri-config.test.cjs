const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { spawnSync } = require("node:child_process");
const {
  mergePatch,
  validateSigningIdentity,
  buildReleaseConfig,
  effectiveConfig,
  verifyEffectiveConfig,
} = require("../scripts/release/tauri-release-config.cjs");

const repoRoot = path.resolve(__dirname, "..");
const script = path.join(repoRoot, "scripts/release/tauri-release-config.cjs");
// Mocked identity only; no real certificate name.
const MOCK_IDENTITY = "Developer ID Application: Example Corp (ABCDE12345)";

test("formal macOS release refuses ad-hoc, empty or non-Developer ID identities", () => {
  assert.throws(() => validateSigningIdentity(undefined), /Missing required secret: APPLE_SIGNING_IDENTITY/);
  assert.throws(() => validateSigningIdentity(""), /Missing required secret/);
  assert.throws(() => validateSigningIdentity("-"), /ad-hoc/);
  assert.throws(() => validateSigningIdentity("Apple Development: Someone (ABCDE12345)"), /Developer ID Application/);
  assert.throws(() => validateSigningIdentity(`${MOCK_IDENTITY}\n`), /whitespace/);
  assert.equal(validateSigningIdentity(MOCK_IDENTITY), MOCK_IDENTITY);
  assert.equal(validateSigningIdentity("0123456789ABCDEF0123456789ABCDEF01234567").length, 40);
});

test("macOS override changes only version, targets and signing identity", () => {
  const release = buildReleaseConfig("macos", "v0.0.8", { APPLE_SIGNING_IDENTITY: MOCK_IDENTITY });
  assert.deepEqual(release, {
    version: "0.0.8",
    bundle: { active: true, targets: ["app", "dmg"], macOS: { signingIdentity: MOCK_IDENTITY } },
  });
  const local = effectiveConfig(repoRoot, "macos", {});
  assert.equal(local.bundle.macOS.signingIdentity, "-", "local builds stay ad-hoc");
  const effective = effectiveConfig(repoRoot, "macos", release);
  assert.equal(effective.bundle.macOS.signingIdentity, MOCK_IDENTITY);
  assert.equal(effective.bundle.macOS.hardenedRuntime, true);
  assert.equal(effective.bundle.macOS.entitlements, "macos/Entitlements.plist");
  assert.equal(effective.bundle.macOS.minimumSystemVersion, "12.0");
  assert.equal(effective.identifier, local.identifier);
  assert.deepEqual(effective.bundle.resources, local.bundle.resources);
  const summary = verifyEffectiveConfig(repoRoot, "macos", release);
  assert.ok(!JSON.stringify(summary).includes("Example Corp"), "summary must not echo the identity");
});

test("effective config check rejects overrides that weaken signing", () => {
  const base = buildReleaseConfig("macos", "v0.0.8", { APPLE_SIGNING_IDENTITY: MOCK_IDENTITY });
  const removeEntitlements = structuredClone(base);
  removeEntitlements.bundle.macOS.entitlements = null;
  const weakened = [
    mergePatch(base, { bundle: { macOS: { hardenedRuntime: false } } }),
    removeEntitlements,
    mergePatch(base, { bundle: { macOS: { signingIdentity: "-" } } }),
    mergePatch(base, { bundle: { macOS: { minimumSystemVersion: "11.0" } } }),
    mergePatch(base, { bundle: { resources: [] } }),
    mergePatch(base, { identifier: "com.example.other" }),
  ];
  for (const config of weakened) {
    assert.throws(() => verifyEffectiveConfig(repoRoot, "macos", config), /changed|ad-hoc/, JSON.stringify(config));
  }
});

test("Windows override keeps the NSIS template and hooks", () => {
  const release = buildReleaseConfig("windows", "v0.0.8");
  assert.deepEqual(release, { version: "0.0.8", bundle: { active: true, targets: ["nsis"] } });
  const effective = effectiveConfig(repoRoot, "windows", release);
  assert.equal(effective.bundle.windows.nsis.template, "windows/installer.nsi");
  assert.equal(effective.bundle.windows.nsis.installerHooks, "windows/hooks.nsh");
  verifyEffectiveConfig(repoRoot, "windows", release);
});

test("CLI reads the identity from the environment and never prints it", () => {
  const out = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "gpt-wrapper-config-")), "release.json");
  const missing = spawnSync(process.execPath, [script, "macos", "v0.0.8", out], {
    encoding: "utf8",
    env: { ...process.env, APPLE_SIGNING_IDENTITY: "" },
  });
  assert.equal(missing.status, 1);
  assert.match(missing.stderr, /Missing required secret: APPLE_SIGNING_IDENTITY/);
  assert.equal(fs.existsSync(out), false);

  const ok = spawnSync(process.execPath, [script, "macos", "v0.0.8", out], {
    encoding: "utf8",
    env: { ...process.env, APPLE_SIGNING_IDENTITY: MOCK_IDENTITY },
  });
  assert.equal(ok.status, 0, ok.stderr);
  assert.ok(!`${ok.stdout}${ok.stderr}`.includes("Example Corp"));
  assert.equal(JSON.parse(fs.readFileSync(out, "utf8")).bundle.macOS.signingIdentity, MOCK_IDENTITY);

  const badTag = spawnSync(process.execPath, [script, "windows", "0.0.8", out], { encoding: "utf8" });
  assert.equal(badTag.status, 1);
});
