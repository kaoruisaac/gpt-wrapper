const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const crypto = require("node:crypto");
const { platformAsset, validateSubset, publishPlatform } = require("../scripts/release/publish-platform.cjs");
const tag = "v0.0.20", sha = "a".repeat(40), id = "123";
const names = { windows: "GPT.Wrapper_0.0.20_x64-setup.exe", macos: "GPT-Wrapper_0.0.20_aarch64.dmg" };
function fixture(platform) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "platform-release-"));
  fs.writeFileSync(path.join(dir, names[platform]), platform);
  return { tag, sha, id, platform, dir };
}
function fake() {
  let release = { id: 123, tag_name: tag, draft: true, prerelease: false, immutable: false, html_url: "https://example.test/release" };
  const assets = [], writes = [];
  const client = {
    tagCommit: () => sha,
    releases: () => [release],
    release: () => ({ ...release }),
    assets: () => assets.map(a => ({ ...a })),
    upload: (tag, file) => {
      writes.push("upload:" + path.basename(file));
      const bytes = fs.readFileSync(file);
      assets.push({ name: path.basename(file), state: "uploaded", size: bytes.length,
        digest: "sha256:" + crypto.createHash("sha256").update(bytes).digest("hex") });
    },
    publish: (id, opts) => { writes.push({ ...opts }); Object.assign(release, opts); },
  };
  return { release, assets, writes, client };
}
for (const first of ["windows", "macos"]) test(first + " can publish before the other platform", () => {
  const f = fake(), second = first === "windows" ? "macos" : "windows";
  const p = fixture(first), q = fixture(second);
  assert.equal(publishPlatform(p, f.client).complete, false);
  assert.deepEqual(f.writes, ["upload:" + names[first], { draft: false, prerelease: true, make_latest: "false" }]);
  assert.equal(publishPlatform(p, f.client).complete, false);
  assert.equal(f.writes.length, 2, "retry does not replace an existing file");
  assert.equal(publishPlatform(q, f.client).complete, true);
  assert.deepEqual(f.writes.slice(2), ["upload:" + names[second], { draft: false, prerelease: false, make_latest: "true" }]);
  assert.equal(publishPlatform(q, f.client).complete, true);
  assert.equal(f.writes.length, 4, "published stable release not modified");
  assert.equal(f.assets.length, 2);
});
test("rejects mismatched, empty or extra files before remote writes", () => {
  const p = fixture("windows"), f = fake();
  assert.throws(() => platformAsset(tag, "macos", p.dir), /exactly one/);
  fs.writeFileSync(path.join(p.dir, names.windows), "");
  assert.throws(() => publishPlatform(p, f.client), /Empty/);
  fs.writeFileSync(path.join(p.dir, "extra.zip"), "x");
  assert.throws(() => publishPlatform(p, f.client), /exactly one/);
  assert.deepEqual(f.writes, []);
});
test("tag moved, wrong release or unknown asset blocks publication", () => {
  const p = fixture("windows"), f = fake();
  f.client.tagCommit = () => "b".repeat(40);
  assert.throws(() => publishPlatform(p, f.client), /tag moved/);
  f.client.tagCommit = () => sha;
  f.client.releases = () => [];
  assert.throws(() => publishPlatform(p, f.client), /identity mismatch/);
  f.client.releases = () => [f.release];
  f.assets.push({ name: "unsigned.zip", size: 1, state: "uploaded", digest: "sha256:" + sha + "a".repeat(24) });
  assert.throws(() => publishPlatform(p, f.client), /Unexpected/);
  assert.deepEqual(f.writes, []);
});
test("partial asset validation requires uploaded, positive size and digest; duplicate rejected", () => {
  const a = { name: names.windows, size: 1, state: "uploaded", digest: "sha256:" + "a".repeat(64) };
  assert.equal(validateSubset(tag, [a]), false);
  assert.throws(() => validateSubset(tag, [a, a]), /duplicate/);
  for (const bad of [{ ...a, size: 0 }, { ...a, state: "starter" }, { ...a, digest: null }]) {
    assert.throws(() => validateSubset(tag, [bad]), /not a verified/);
  }
});
test("upload checksum mismatch leaves release unpublished", () => {
  const f = fake(), p = fixture("windows");
  const original = f.client.upload;
  f.client.upload = (...args) => { original(...args); f.assets[0].digest = "sha256:" + "b".repeat(64); };
  assert.throws(() => publishPlatform(p, f.client), /does not match/);
  assert.equal(f.release.draft, true);
  assert.equal(f.writes.length, 1);
});
test("immutable or partial stable release cannot be modified", () => {
  const f = fake(), p = fixture("windows");
  f.release.immutable = true;
  assert.throws(() => publishPlatform(p, f.client), /immutable/);
  f.release.immutable = false;
  f.release.draft = false;
  assert.throws(() => publishPlatform(p, f.client), /stable release/);
  assert.deepEqual(f.writes, []);
});
test("workflow separates dependencies and Apple validation", () => {
  const main = fs.readFileSync(path.join(__dirname, "../.github/workflows/release.yml"), "utf8");
  const publish = fs.readFileSync(path.join(__dirname, "../.github/workflows/release-platform.yml"), "utf8");
  assert.match(main, /publish_windows:\s+name:.*\n\s+needs: \[prepare, draft, windows\]/);
  assert.match(main, /publish_macos:\s+name:.*\n\s+needs: \[prepare, draft, macos\]/);
  assert.doesNotMatch(main.slice(main.indexOf("  prepare:"), main.indexOf("  draft:")), /APPLE_/);
  assert.match(main.slice(main.indexOf("  macos:")), /Missing required secret/);
  assert.match(publish, /release-assets-.*inputs.release_tag/);
  assert.match(publish, /actions\/download-artifact/);
  assert.doesNotMatch(publish, /--clobber/);
});
