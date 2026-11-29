// Checks the JSON written by
//   xcrun notarytool submit <file> ... --wait --output-format json
// and succeeds only for status "Accepted". Rejected, Invalid, In Progress,
// missing or unparsable results all fail.
//
//   node scripts/release/notary-result.cjs <result.json>          exit 0 only if Accepted
//   node scripts/release/notary-result.cjs --print-id <result.json>  print the submission id, if any
const fs = require("node:fs");

function parseNotaryResult(text) {
  let data;
  try {
    data = JSON.parse(text);
  } catch {
    throw new Error("notarytool did not produce a JSON result");
  }
  if (data === null || typeof data !== "object" || Array.isArray(data)) {
    throw new Error("notarytool result is not a JSON object");
  }
  return data;
}

function assertAccepted(text) {
  const data = parseNotaryResult(text);
  const id = typeof data.id === "string" ? data.id : "<unknown>";
  if (data.status !== "Accepted") {
    throw new Error(
      `Notarization was not accepted (submission ${id}, status ${JSON.stringify(data.status ?? null)}` +
        (data.message ? `: ${data.message}` : "") +
        ")",
    );
  }
  return { id, status: data.status };
}

function submissionId(text) {
  try {
    const id = parseNotaryResult(text).id;
    return typeof id === "string" && /^[0-9A-Fa-f-]{36}$/.test(id) ? id : "";
  } catch {
    return "";
  }
}

if (require.main === module) {
  const args = process.argv.slice(2);
  try {
    if (args[0] === "--print-id" && args.length === 2) {
      const id = fs.existsSync(args[1]) ? submissionId(fs.readFileSync(args[1], "utf8")) : "";
      if (id) console.log(id);
    } else if (args.length === 1) {
      const { id, status } = assertAccepted(fs.readFileSync(args[0], "utf8"));
      console.log(`Notarization ${status}: submission ${id}`);
    } else {
      throw new Error("Usage: notary-result.cjs [--print-id] <result.json>");
    }
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}

module.exports = { parseNotaryResult, assertAccepted, submissionId };
