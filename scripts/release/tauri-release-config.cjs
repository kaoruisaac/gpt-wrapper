// Writes the temporary Tauri `--config` override for a formal release build
// and verifies the effective (merged) configuration.
//
//   node scripts/release/tauri-release-config.cjs windows <tag> <out.json>
//   APPLE_SIGNING_IDENTITY=... node scripts/release/tauri-release-config.cjs macos <tag> <out.json>
//
// The macOS identity is read from the environment only, so it never appears in
// a command line. The override replaces nothing but version, bundle targets and
// (macOS) the ad-hoc signingIdentity "-"; hardened runtime, entitlements,
// minimum macOS version, identifier and resources stay those committed in
// tauri.conf.json / tauri.macos.conf.json. A formal macOS release refuses an
// ad-hoc, empty or non-Developer ID identity.
const fs = require("node:fs");
const path = require("node:path");
const { parseReleaseTag } = require("./release-metadata.cjs");

const DEVELOPER_ID_PREFIX = "Developer ID Application: ";
const SHA1_IDENTITY = /^[0-9A-Fa-f]{40}$/;

function isPlainObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

// JSON Merge Patch (RFC 7396), as Tauri applies platform and --config files.
function mergePatch(target, patch) {
  if (!isPlainObject(patch)) return patch;
  const result = isPlainObject(target) ? { ...target } : {};
  for (const [key, value] of Object.entries(patch)) {
    if (value === null) delete result[key];
    else result[key] = mergePatch(result[key], value);
  }
  return result;
}

function validateSigningIdentity(identity) {
  if (typeof identity !== "string" || identity.trim() === "") {
    throw new Error("Missing required secret: APPLE_SIGNING_IDENTITY");
  }
  if (identity.trim() === "-") {
    throw new Error("APPLE_SIGNING_IDENTITY must not be the ad-hoc identity '-' for a formal release");
  }
  if (identity !== identity.trim() || /[\r\n]/.test(identity)) {
    throw new Error("APPLE_SIGNING_IDENTITY must not contain surrounding whitespace or line breaks");
  }
  if (!identity.startsWith(DEVELOPER_ID_PREFIX) && !SHA1_IDENTITY.test(identity)) {
    throw new Error('APPLE_SIGNING_IDENTITY must be a "Developer ID Application: ..." identity');
  }
  return identity;
}

function buildReleaseConfig(platform, tag, env = process.env) {
  const version = parseReleaseTag(tag);
  if (platform === "windows") {
    return { version, bundle: { active: true, targets: ["nsis"] } };
  }
  if (platform === "macos") {
    const signingIdentity = validateSigningIdentity(env.APPLE_SIGNING_IDENTITY);
    return { version, bundle: { active: true, targets: ["app", "dmg"], macOS: { signingIdentity } } };
  }
  throw new Error(`Unknown platform: ${platform}`);
}

function effectiveConfig(root, platform, releaseConfig) {
  const tauriDir = path.join(root, "src-tauri");
  let config = JSON.parse(fs.readFileSync(path.join(tauriDir, "tauri.conf.json"), "utf8"));
  const platformFile = path.join(tauriDir, `tauri.${platform}.conf.json`);
  if (fs.existsSync(platformFile)) config = mergePatch(config, JSON.parse(fs.readFileSync(platformFile, "utf8")));
  return mergePatch(config, releaseConfig);
}

function assertEqual(actual, expected, label) {
  if (JSON.stringify(actual) !== JSON.stringify(expected)) {
    throw new Error(`Effective release config changed ${label}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
  }
}

// Every field other than the ones the release override is allowed to set must
// be identical to the committed (local build) configuration.
function verifyEffectiveConfig(root, platform, releaseConfig) {
  const committed = effectiveConfig(root, platform, {});
  const effective = effectiveConfig(root, platform, releaseConfig);
  const version = releaseConfig.version;
  assertEqual(effective.version, version, "version");
  assertEqual(effective.identifier, committed.identifier, "identifier");
  assertEqual(effective.productName, committed.productName, "productName");
  assertEqual(effective.bundle.resources, committed.bundle.resources, "bundle.resources");
  assertEqual(effective.bundle.icon, committed.bundle.icon, "bundle.icon");
  assertEqual(effective.bundle.windows, committed.bundle.windows, "bundle.windows");
  if (platform === "windows") {
    assertEqual(effective.bundle.targets, ["nsis"], "bundle.targets");
    return { version, identifier: effective.identifier, targets: effective.bundle.targets };
  }
  const mac = effective.bundle.macOS ?? {};
  const committedMac = committed.bundle.macOS ?? {};
  validateSigningIdentity(mac.signingIdentity);
  assertEqual(effective.bundle.targets, ["app", "dmg"], "bundle.targets");
  assertEqual(mac.hardenedRuntime, true, "bundle.macOS.hardenedRuntime");
  assertEqual(mac.hardenedRuntime, committedMac.hardenedRuntime, "bundle.macOS.hardenedRuntime");
  assertEqual(mac.entitlements, committedMac.entitlements, "bundle.macOS.entitlements");
  assertEqual(mac.minimumSystemVersion, committedMac.minimumSystemVersion, "bundle.macOS.minimumSystemVersion");
  const { signingIdentity: _ignored, ...restMac } = mac;
  const { signingIdentity: _committedIgnored, ...restCommitted } = committedMac;
  assertEqual(restMac, restCommitted, "bundle.macOS (other than signingIdentity)");
  return {
    version,
    identifier: effective.identifier,
    targets: effective.bundle.targets,
    signingIdentity: "<Developer ID Application from APPLE_SIGNING_IDENTITY>",
    hardenedRuntime: mac.hardenedRuntime,
    entitlements: mac.entitlements,
    minimumSystemVersion: mac.minimumSystemVersion,
    resources: effective.bundle.resources,
  };
}

function main(argv) {
  const [platform, tag, out] = argv;
  if (!platform || !tag || !out || argv.length !== 3) {
    throw new Error("Usage: tauri-release-config.cjs <windows|macos> <tag> <out.json>");
  }
  const root = path.resolve(__dirname, "..", "..");
  const releaseConfig = buildReleaseConfig(platform, tag);
  const summary = verifyEffectiveConfig(root, platform, releaseConfig);
  fs.writeFileSync(out, JSON.stringify(releaseConfig, null, 2) + "\n", { encoding: "utf8", mode: 0o600 });
  console.log(`Effective ${platform} release config: ${JSON.stringify(summary)}`);
}

if (require.main === module) {
  try {
    main(process.argv.slice(2));
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}

module.exports = { mergePatch, validateSigningIdentity, buildReleaseConfig, effectiveConfig, verifyEffectiveConfig };
