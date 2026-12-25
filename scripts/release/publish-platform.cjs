// Publish exactly one verified platform artifact. All writes are restricted to
// the release for the verified tag; the first platform makes a prerelease,
// the second promotes it. Existing uploaded assets are never clobbered.
const fs = require("node:fs");
const path = require("node:path");
const crypto = require("node:crypto");
const { execFileSync } = require("node:child_process");
const { parseReleaseTag, expectedAssetNames } = require("./release-metadata.cjs");

function platformAsset(tag, platform, dir) {
  const expected = expectedAssetNames(parseReleaseTag(tag));
  const index = { windows: 0, macos: 1 }[platform];
  if (index !== 0 && index !== 1) throw new Error("Unknown release platform");
  const name = expected[index];
  const files = fs.readdirSync(dir, { withFileTypes: true });
  if (files.length !== 1 || files[0].name !== name || !files[0].isFile()) {
    throw new Error("Expected exactly one verified platform asset: " + name);
  }
  const file = path.resolve(dir, name);
  const size = fs.statSync(file).size;
  if (size <= 0) throw new Error("Empty asset: " + name);
  const digest = "sha256:" + crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
  return { name, file, size, digest };
}

function validateSubset(tag, assets) {
  const expected = expectedAssetNames(parseReleaseTag(tag));
  if (!Array.isArray(assets)) throw new Error("Asset response must be an array");
  const names = new Set();
  for (const a of assets) {
    if (!expected.includes(a.name) || names.has(a.name)) throw new Error("Unexpected or duplicate asset: " + a.name);
    if (a.state !== "uploaded" || !Number.isSafeInteger(a.size) || a.size <= 0 ||
        !/^sha256:[0-9a-f]{64}$/.test(a.digest || "")) {
      throw new Error("Asset is not a verified non-empty upload: " + a.name);
    }
    names.add(a.name);
  }
  return names.size === expected.length;
}

function publishPlatform({ tag, sha, id, platform, dir }, client) {
  parseReleaseTag(tag);
  if (!/^[0-9a-f]{40}$/.test(sha) || !/^[1-9][0-9]*$/.test(String(id))) throw new Error("Invalid release identity");
  const staged = platformAsset(tag, platform, dir);
  const assertIdentity = () => {
    if (client.tagCommit(tag) !== sha) throw new Error("Remote tag moved; refusing publication");
    const matching = client.releases().filter(r => r.tag_name === tag);
    if (matching.length !== 1 || String(matching[0].id) !== String(id)) throw new Error("Release identity mismatch");
    const release = client.release(id);
    if (String(release.id) !== String(id) || release.tag_name !== tag) throw new Error("Wrong release tag");
    return release;
  };
  let release = assertIdentity();
  let assets = client.assets(id);
  let complete = validateSubset(tag, assets);
  if (!release.draft && !release.prerelease) {
    if (!complete) throw new Error("Refusing to modify an already-published stable release");
    return { url: release.html_url, complete: true, changed: false };
  }
  if (release.immutable) throw new Error("Release is immutable; cannot append assets");
  const existing = assets.find(a => a.name === staged.name);
  if (!existing) {
    // Recheck immediately before mutation; the caller serializes these jobs.
    assertIdentity();
    client.upload(tag, staged.file);
    assets = client.assets(id);
    complete = validateSubset(tag, assets);
    const uploaded = assets.find(a => a.name === staged.name);
    if (!uploaded || uploaded.size !== staged.size || uploaded.digest !== staged.digest)
      throw new Error("Uploaded asset does not match verified local bytes");
  } else {
    // Preserve verified prior uploads across reruns, even if a rebuild is not
    // byte-for-byte reproducible; never overwrite a published asset.
    if (release.draft && (existing.size !== staged.size || existing.digest !== staged.digest))
      throw new Error("Existing draft asset differs from staged bytes; refusing to replace it");
  }
  release = assertIdentity();
  assets = client.assets(id);
  complete = validateSubset(tag, assets);
  if (!assets.some(a => a.name === staged.name)) throw new Error("Expected asset missing");
  if (release.draft || release.prerelease === complete) {
    // Partial downloads are public but not latest; full releases become latest.
    client.publish(id, { draft: false, prerelease: !complete, make_latest: complete ? "true" : "false" });
  }
  const after = assertIdentity();
  const finalAssets = client.assets(id);
  if (validateSubset(tag, finalAssets) !== complete ||
      !finalAssets.some(a => a.name === staged.name) ||
      after.draft || after.prerelease !== !complete)
    throw new Error("Unexpected release state after publishing");
  return { url: after.html_url, complete, changed: true };
}

function githubClient(repo) {
  if (!/^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/.test(repo || "")) throw new Error("Invalid GH_REPO");
  const gh = args => execFileSync("gh", args, { encoding: "utf8", stdio: ["ignore", "pipe", "inherit"] }).trim();
  const api = (endpoint, ...args) => gh(["api", "repos/" + repo + "/" + endpoint, ...args]);
  const pages = endpoint => JSON.parse(api(endpoint + "?per_page=100", "--paginate", "--slurp")).flat();
  return {
    tagCommit: tag => api("commits/" + tag, "--jq", ".sha"),
    releases: () => pages("releases"),
    release: id => JSON.parse(api("releases/" + id)),
    assets: id => pages("releases/" + id + "/assets"),
    upload: (tag, file) => gh(["release", "upload", tag, file, "--repo", repo]),
    publish: (id, state) => api("releases/" + id, "-X", "PATCH", "-F", "draft=" + state.draft,
      "-F", "prerelease=" + state.prerelease, "-f", "make_latest=" + state.make_latest),
  };
}

if (require.main === module) {
  try {
    const [tag, sha, id, platform, dir] = process.argv.slice(2);
    if (process.argv.length !== 7) throw new Error("Usage: publish-platform.cjs <tag> <sha> <release-id> <windows|macos> <dir>");
    const result = publishPlatform({ tag, sha, id, platform, dir }, githubClient(process.env.GH_REPO));
    const line = (result.complete ? "Complete release: " : "Partial prerelease: ") + result.url;
    console.log(line);
    if (process.env.GITHUB_STEP_SUMMARY) fs.appendFileSync(process.env.GITHUB_STEP_SUMMARY, line + "\n");
  } catch (e) {
    console.error(e.message);
    process.exitCode = 1;
  }
}
module.exports = { platformAsset, validateSubset, publishPlatform };
