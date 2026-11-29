// Release metadata checks for the unified GitHub Release workflow.
//
//   node scripts/release/release-metadata.cjs verify-tag <tag>
//     Strict vX.Y.Z check plus version sync across package.json,
//     package-lock.json, src-tauri/Cargo.toml, src-tauri/Cargo.lock and
//     src-tauri/tauri.conf.json. Prints the version on success.
//   node scripts/release/release-metadata.cjs check-assets <dir> <tag>
//     The staged asset directory must hold exactly the expected, non-empty
//     release assets.
//   node scripts/release/release-metadata.cjs check-release <tag> <assets.json> [<dir>]
//     The draft release's asset list (GitHub API JSON array) must equal the
//     expected set; with <dir>, sizes must match the staged files.
const fs = require("node:fs");
const path = require("node:path");

const TAG_PATTERN = /^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$/;
const CRATE_NAME = "gpt-wrapper";

function parseReleaseTag(tag) {
  if (typeof tag !== "string" || !TAG_PATTERN.test(tag)) {
    throw new Error(`Expected a release tag in vX.Y.Z format, got: ${JSON.stringify(tag)}`);
  }
  return tag.slice(1);
}

function readJson(root, file) {
  return JSON.parse(fs.readFileSync(path.join(root, file), "utf8"));
}

function cargoPackageVersion(cargoToml) {
  const section = cargoToml.match(/^\[package\][ \t]*\r?\n([\s\S]*?)(?=^\[|(?![\s\S]))/m)?.[1];
  return section?.match(/^version[ \t]*=[ \t]*"([^"\r\n]*)"/m)?.[1] ?? null;
}

function cargoLockVersion(cargoLock, crate = CRATE_NAME) {
  const blocks = cargoLock.split(/^\[\[package\]\][ \t]*\r?\n/m).slice(1);
  const matches = blocks
    .filter((block) => block.match(/^name[ \t]*=[ \t]*"([^"]*)"/m)?.[1] === crate)
    .map((block) => block.match(/^version[ \t]*=[ \t]*"([^"]*)"/m)?.[1] ?? null);
  if (matches.length !== 1) {
    throw new Error(`src-tauri/Cargo.lock must contain exactly one "${crate}" package entry, found ${matches.length}`);
  }
  return matches[0];
}

function readProjectVersions(root) {
  const lock = readJson(root, "package-lock.json");
  return {
    "package.json": readJson(root, "package.json").version ?? null,
    "package-lock.json": lock.version ?? null,
    'package-lock.json packages[""]': lock.packages?.[""]?.version ?? null,
    "src-tauri/Cargo.toml": cargoPackageVersion(fs.readFileSync(path.join(root, "src-tauri/Cargo.toml"), "utf8")),
    "src-tauri/Cargo.lock": cargoLockVersion(fs.readFileSync(path.join(root, "src-tauri/Cargo.lock"), "utf8")),
    "src-tauri/tauri.conf.json": readJson(root, "src-tauri/tauri.conf.json").version ?? null,
  };
}

function verifyReleaseVersions(root, tag) {
  const version = parseReleaseTag(tag);
  const versions = readProjectVersions(root);
  const mismatched = Object.entries(versions).filter(([, value]) => value !== version);
  if (mismatched.length > 0) {
    const detail = mismatched.map(([file, value]) => `${file}=${JSON.stringify(value)}`).join(", ");
    throw new Error(
      `Tag ${tag} does not match project version(s): ${detail}. ` +
        `Run "npm run version ${version}" and commit before tagging.`,
    );
  }
  return version;
}

// Windows keeps the exact name earlier releases were published under
// (GitHub turns the space of "GPT Wrapper_..." into a dot).
function expectedAssetNames(version) {
  return [`GPT.Wrapper_${version}_x64-setup.exe`, `GPT-Wrapper_${version}_aarch64.dmg`];
}

function checkStagedAssets(dir, tag) {
  const expected = expectedAssetNames(parseReleaseTag(tag));
  const files = fs.readdirSync(dir, { withFileTypes: true });
  const found = files.map((entry) => entry.name).sort();
  const nonFiles = files.filter((entry) => !entry.isFile()).map((entry) => entry.name);
  if (nonFiles.length > 0) throw new Error(`Unexpected non-file entries in ${dir}: ${nonFiles.join(", ")}`);
  const missing = expected.filter((name) => !found.includes(name));
  const unexpected = found.filter((name) => !expected.includes(name));
  if (missing.length || unexpected.length) {
    throw new Error(
      `Release asset set mismatch. Missing: [${missing.join(", ")}]; unexpected: [${unexpected.join(", ")}]`,
    );
  }
  return expected.map((name) => {
    const size = fs.statSync(path.join(dir, name)).size;
    if (size === 0) throw new Error(`Release asset is empty: ${name}`);
    return { name, size };
  });
}

function checkReleaseAssets(tag, releaseAssets, staged = null) {
  const expected = expectedAssetNames(parseReleaseTag(tag));
  const names = releaseAssets.map((asset) => asset.name);
  const duplicates = names.filter((name, index) => names.indexOf(name) !== index);
  const missing = expected.filter((name) => !names.includes(name));
  const unexpected = names.filter((name) => !expected.includes(name));
  if (duplicates.length || missing.length || unexpected.length) {
    throw new Error(
      `Draft release asset mismatch. Missing: [${missing.join(", ")}]; ` +
        `unexpected: [${unexpected.join(", ")}]; duplicate: [${duplicates.join(", ")}]`,
    );
  }
  for (const asset of releaseAssets) {
    if (asset.state !== undefined && asset.state !== "uploaded") {
      throw new Error(`Release asset ${asset.name} is not fully uploaded (state: ${asset.state})`);
    }
    if (staged) {
      const local = staged.find((item) => item.name === asset.name);
      if (!local || local.size !== asset.size) {
        throw new Error(`Release asset ${asset.name} size ${asset.size} differs from verified file size ${local?.size}`);
      }
    }
  }
  return expected;
}

function main(argv) {
  const [command, ...args] = argv;
  const root = path.resolve(__dirname, "..", "..");
  if (command === "verify-tag" && args.length === 1) {
    console.log(verifyReleaseVersions(root, args[0]));
  } else if (command === "check-assets" && args.length === 2) {
    for (const { name, size } of checkStagedAssets(args[0], args[1])) console.log(`${name}\t${size} bytes`);
  } else if (command === "check-release" && (args.length === 2 || args.length === 3)) {
    const assets = JSON.parse(fs.readFileSync(args[1], "utf8"));
    if (!Array.isArray(assets)) throw new Error("Release asset JSON must be an array");
    const staged = args[2] ? checkStagedAssets(args[2], args[0]) : null;
    for (const name of checkReleaseAssets(args[0], assets, staged)) console.log(`verified ${name}`);
  } else {
    throw new Error(
      "Usage: release-metadata.cjs verify-tag <tag> | check-assets <dir> <tag> | check-release <tag> <assets.json> [<dir>]",
    );
  }
}

if (require.main === module) {
  try {
    main(process.argv.slice(2));
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}

module.exports = {
  parseReleaseTag,
  cargoPackageVersion,
  cargoLockVersion,
  readProjectVersions,
  verifyReleaseVersions,
  expectedAssetNames,
  checkStagedAssets,
  checkReleaseAssets,
};
