// xcrun wrapper used by the release workflow (.github/scripts/xcrun is put
// first on PATH). Every command except `xcrun stapler staple ...` passes
// straight through to /usr/bin/xcrun with inherited stdio and exit status.
//
// Tauri does not check xcrun stapler's exit status after notarizing the .app,
// so a transient ticket-service failure could package an unstapled app into
// the DMG. For `stapler staple`, this wrapper retries up to three times and
// only succeeds once `stapler validate` confirms the ticket. The workflow also
// validates the app and DMG again after the build.
//
// Diagnostics (exit statuses and stapler output, which contain no secrets) go
// to GPT_WRAPPER_STAPLER_LOG_PATH when set, otherwise to stderr.
const { spawnSync } = require("node:child_process");
const { appendFileSync } = require("node:fs");

const MAX_ATTEMPTS = 3;
const RETRY_DELAYS_MS = [5000, 15000];

function invokeSystemXcrun(args, capture) {
  const result = spawnSync("/usr/bin/xcrun", args, {
    encoding: "utf8",
    stdio: capture ? "pipe" : "inherit",
  });
  return {
    status: result.status,
    error: result.error,
    stdout: result.stdout || "",
    stderr: result.stderr || "",
  };
}

function recordDiagnostics(message) {
  const line = `[${new Date().toISOString()}] ${message}\n`;
  if (process.env.GPT_WRAPPER_STAPLER_LOG_PATH) {
    appendFileSync(process.env.GPT_WRAPPER_STAPLER_LOG_PATH, line);
  } else {
    process.stderr.write(line);
  }
}

function describeResult(command, result, record) {
  const status = result.error ? `spawn error: ${result.error.message}` : `exit status: ${result.status ?? "unknown"}`;
  record(`${command}: ${status}`);
  if (result.stdout?.trim()) record(`${command} stdout:\n${result.stdout.trim()}`);
  if (result.stderr?.trim()) record(`${command} stderr:\n${result.stderr.trim()}`);
}

async function runXcrun(
  args,
  {
    invoke = invokeSystemXcrun,
    delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
    record = recordDiagnostics,
    maxAttempts = MAX_ATTEMPTS,
    retryDelaysMs = RETRY_DELAYS_MS,
  } = {},
) {
  if (args[0] !== "stapler" || args[1] !== "staple") {
    const result = invoke(args, false);
    return result.error ? 1 : (result.status ?? 1);
  }

  const target = args.at(-1);
  if (args.length < 3 || !target || target.startsWith("-")) {
    record("Refusing stapler staple without an artifact path.");
    return 1;
  }

  for (let attempt = 1; attempt <= maxAttempts; attempt++) {
    record(`Stapling ${target}: attempt ${attempt}/${maxAttempts}`);
    const staple = invoke(args, true);
    describeResult("stapler staple", staple, record);

    if (!staple.error && staple.status === 0) {
      const validate = invoke(["stapler", "validate", target], true);
      describeResult("stapler validate", validate, record);
      if (!validate.error && validate.status === 0) {
        record(`Stapling and ticket validation succeeded: ${target}`);
        return 0;
      }
    }

    if (attempt < maxAttempts) {
      const waitMs = retryDelaysMs[attempt - 1] ?? retryDelaysMs.at(-1) ?? 15000;
      record(`Stapling not verified; retrying after ${waitMs}ms`);
      await delay(waitMs);
    }
  }

  record(`Stapling failed after ${maxAttempts} attempts: ${target}`);
  return 1;
}

if (require.main === module) {
  runXcrun(process.argv.slice(2)).then(
    (status) => {
      process.exitCode = status;
    },
    (error) => {
      recordDiagnostics(`xcrun wrapper error: ${error.message}`);
      process.exitCode = 1;
    },
  );
}

module.exports = { runXcrun, MAX_ATTEMPTS, RETRY_DELAYS_MS };
