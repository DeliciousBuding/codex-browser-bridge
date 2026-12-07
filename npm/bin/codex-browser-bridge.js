#!/usr/bin/env node

const fs = require("fs");
const path = require("path");
const { spawn } = require("child_process");
const { resolveTarget, runtimeGlibc } = require("../scripts/install");
const { refreshUpdateCache } = require("../scripts/update-check");

let executable;
try {
  ({ executable } = resolveTarget(process.platform, process.arch, process.platform === "linux" ? runtimeGlibc() : undefined));
} catch (err) {
  console.error(err.message);
  process.exit(1);
}
const exe = path.join(__dirname, executable);

if (!fs.existsSync(exe)) {
  console.error(`${executable} is missing. Reinstall the package with lifecycle scripts enabled.`);
  process.exit(1);
}

function start() {
  const child = spawn(exe, process.argv.slice(2), { stdio: "inherit" });
  // Windows delivers console Ctrl+C to the child too. Keep the wrapper alive
  // while the bridge cleans up, since child.kill() would terminate it immediately.
  const windows = process.platform === "win32";
  const signals = windows ? ["SIGINT"] : ["SIGINT", "SIGTERM"];
  const onSignal = windows ? () => {} : (signal) => child.kill(signal);
  for (const signal of signals) process.on(signal, onSignal);

  child.once("error", (err) => {
    console.error(`failed to start ${executable}: ${err.message}`);
    process.exit(1);
  });

  child.once("exit", (code, signal) => {
    for (const name of signals) process.removeListener(name, onSignal);
    if (!windows && signal) process.kill(process.pid, signal);
    else process.exitCode = code ?? 1;
  });
}

// Refresh the published-version cache at most once a day with a short bounded
// request, so `doctor` and MCP startup can report a newer release. Version and
// help output stay instant, and a slow or unreachable registry never blocks a
// start for more than the request timeout.
const instant = process.argv.slice(2).some((arg) => ["--version", "-V", "--help", "-h"].includes(arg));
if (instant) start();
else refreshUpdateCache().catch(() => null).then(start);
