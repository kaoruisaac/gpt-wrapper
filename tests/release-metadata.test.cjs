const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { spawnSync } = require("node:child_process");
const {
  parseReleaseTag,
  cargoLockVersion,
  readProjectVersions,
  verifyReleaseVersions,
  expectedAssetNames,
  checkStagedAssets,
  checkReleaseAssets,
} = require("../scripts/release/release-metadata.cjs");

const repoRoot = path.resolve(__dirname, "..");

function tempDir() {
  return fs.mkdtempSync(path.join(os.tmpdir(), "gpt-wrapper-release-"));
}

function fixtureProject(versions = {}) {
  const v = { pkg: "1.2.3", lock: "1.2.3", lockRoot: "1.2.3", cargo: "1.2.3", cargoLock: "1.2.3", tauri: "1.2.3", ...versions };
  const root = tempDir();
  fs.mkdirSync(path.join(root, "src-tauri"));
  fs.writeFileSync(path.join(root, "package.json"), JSON.stringify({ name: "gpt-wrapper", version: v.pkg }));
  fs.writeFileSync(
    path.join(root, "package-lock.json"),
    JSON.stringify({ name: "gpt-wrapper", version: v.lock, packages: { "": { version: v.lockRoot } } }),
  );
  fs.writeFileSync(
    path.join(root, "src-tauri/Cargo.toml"),
    `[package]\nname = "gpt-wrapper"\nversion = "${v.cargo}"\n\n[dependencies]\nserde = { version = "1.0.0" }\n`,
  );
  fs.writeFileSync(
    path.join(root, "src-tauri/Cargo.lock"),
    `version = 4\n\n[[package]]\nname = "gpt-wrapper"\nversion = "${v.cargoLock}"\n\n[[package]]\nname = "serde"\nversion = "1.0.0"\n`,
  );
  fs.writeFileSync(path.join(root, "src-tauri/tauri.conf.json"), JSON.stringify({ version: v.tauri }));
  return root;
}

test("accepts only strict vX.Y.Z tags", () => {
  assert.equal(parseReleaseTag("v0.0.8"), "0.0.8");
  assert.equal(parseReleaseTag("v10.20.30"), "10.20.30");
  for (const bad of ["0.0.8", "v0.0", "v0.0.8-beta", "v01.0.0", "v0.0.8 ", "V0.0.8", "v0.0.8+1", "refs/tags/v0.0.8", "", undefined]) {
    assert.throws(() => parseReleaseTag(bad), /vX\.Y\.Z/, String(bad));
  }
});

test("all five version sources must match the tag", () => {
  assert.equal(verifyReleaseVersions(fixtureProject(), "v1.2.3"), "1.2.3");
  const cases = {
    pkg: /package\.json="1\.2\.4"/,
    lock: /package-lock\.json="1\.2\.4"/,
    lockRoot: /packages\[""\]="1\.2\.4"/,
    cargo: /Cargo\.toml="1\.2\.4"/,
    cargoLock: /Cargo\.lock="1\.2\.4"/,
    tauri: /tauri\.conf\.json="1\.2\.4"/,
  };
  for (const [key, pattern] of Object.entries(cases)) {
    assert.throws(() => verifyReleaseVersions(fixtureProject({ [key]: "1.2.4" }), "v1.2.3"), pattern, key);
  }
  assert.throws(() => verifyReleaseVersions(fixtureProject(), "v1.2.4"), /npm run version 1\.2\.4/);
});

test("Cargo.lock must contain exactly one root crate entry", () => {
  assert.equal(cargoLockVersion('[[package]]\nname = "gpt-wrapper"\nversion = "1.0.0"\n'), "1.0.0");
  assert.throws(() => cargoLockVersion('[[package]]\nname = "other"\nversion = "1.0.0"\n'), /found 0/);
  assert.throws(
    () => cargoLockVersion('[[package]]\nname = "gpt-wrapper"\nversion = "1.0.0"\n\n[[package]]\nname = "gpt-wrapper"\nversion = "2.0.0"\n'),
    /found 2/,
  );
});

test("the repository's own versions are in sync", () => {
  const versions = Object.values(readProjectVersions(repoRoot));
  assert.equal(new Set(versions).size, 1, JSON.stringify(readProjectVersions(repoRoot)));
  assert.equal(verifyReleaseVersions(repoRoot, `v${versions[0]}`), versions[0]);
});

test("expected asset names distinguish OS and architecture and keep the Windows name", () => {
  assert.deepEqual(expectedAssetNames("0.0.8"), ["GPT.Wrapper_0.0.8_x64-setup.exe", "GPT-Wrapper_0.0.8_aarch64.dmg"]);
});

test("staged asset directory must hold exactly the expected non-empty files", () => {
  const dir = tempDir();
  fs.writeFileSync(path.join(dir, "GPT.Wrapper_0.0.8_x64-setup.exe"), "exe");
  assert.throws(() => checkStagedAssets(dir, "v0.0.8"), /Missing: \[GPT-Wrapper_0\.0\.8_aarch64\.dmg\]/);
  fs.writeFileSync(path.join(dir, "GPT-Wrapper_0.0.8_aarch64.dmg"), "");
  assert.throws(() => checkStagedAssets(dir, "v0.0.8"), /empty: GPT-Wrapper_0\.0\.8_aarch64\.dmg/);
  fs.writeFileSync(path.join(dir, "GPT-Wrapper_0.0.8_aarch64.dmg"), "dmg!");
  assert.deepEqual(checkStagedAssets(dir, "v0.0.8"), [
    { name: "GPT.Wrapper_0.0.8_x64-setup.exe", size: 3 },
    { name: "GPT-Wrapper_0.0.8_aarch64.dmg", size: 4 },
  ]);
  fs.writeFileSync(path.join(dir, "GPT-Wrapper_0.0.8_aarch64_unsigned.app.zip"), "zip");
  assert.throws(() => checkStagedAssets(dir, "v0.0.8"), /unexpected: \[GPT-Wrapper_0\.0\.8_aarch64_unsigned\.app\.zip\]/);
});

test("draft release asset list must equal the verified set", () => {
  const staged = [
    { name: "GPT.Wrapper_0.0.8_x64-setup.exe", size: 3 },
    { name: "GPT-Wrapper_0.0.8_aarch64.dmg", size: 4 },
  ];
  const good = staged.map((asset) => ({ ...asset, state: "uploaded" }));
  assert.deepEqual(checkReleaseAssets("v0.0.8", good, staged), staged.map((asset) => asset.name));
  assert.throws(() => checkReleaseAssets("v0.0.8", good.slice(0, 1), staged), /Missing/);
  assert.throws(() => checkReleaseAssets("v0.0.8", [...good, { name: "extra.zip", size: 1 }], staged), /unexpected: \[extra\.zip\]/);
  assert.throws(() => checkReleaseAssets("v0.0.8", [good[0], { ...good[1], size: 5 }], staged), /differs/);
  assert.throws(() => checkReleaseAssets("v0.0.8", [good[0], { ...good[1], state: "starter" }], staged), /not fully uploaded/);
});

test("CLI exits non-zero on a mismatched tag", () => {
  const script = path.join(repoRoot, "scripts/release/release-metadata.cjs");
  const bad = spawnSync(process.execPath, [script, "verify-tag", "v999.0.0"], { encoding: "utf8" });
  assert.equal(bad.status, 1);
  assert.match(bad.stderr, /does not match/);
  const malformed = spawnSync(process.execPath, [script, "verify-tag", "v1.0.0-rc1"], { encoding: "utf8" });
  assert.equal(malformed.status, 1);
});

test("update-version syncs every version source including Cargo.lock", () => {
  const root = fixtureProject({ pkg: "1.2.3" });
  fs.mkdirSync(path.join(root, "scripts"));
  fs.copyFileSync(path.join(repoRoot, "scripts/update-version.js"), path.join(root, "scripts/update-version.js"));
  const result = spawnSync(process.execPath, [path.join(root, "scripts/update-version.js"), "1.3.0"], { encoding: "utf8" });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(verifyReleaseVersions(root, "v1.3.0"), "1.3.0");
  const lock = fs.readFileSync(path.join(root, "src-tauri/Cargo.lock"), "utf8");
  assert.match(lock, /name = "serde"\nversion = "1\.0\.0"/);
  assert.match(fs.readFileSync(path.join(root, "src-tauri/Cargo.toml"), "utf8"), /serde = \{ version = "1\.0\.0" \}/);
});
