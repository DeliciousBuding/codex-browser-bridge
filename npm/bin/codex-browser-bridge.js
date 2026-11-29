#!/usr/bin/env node

const fs = require("fs");
const path = require("path");
const { spawn } = require("child_process");
const { resolveTarget, runtimeGlibc } = require("../scripts/install");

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

const child = spawn(exe, process.argv.slice(2), { stdio: "inherit" });
const forwardSignal = (signal) => child.kill(signal);
process.on("SIGINT", forwardSignal);
process.on("SIGTERM", forwardSignal);

child.once("error", (err) => {
  console.error(`failed to start ${executable}: ${err.message}`);
  process.exit(1);
});

child.once("exit", (code, signal) => {
  process.removeListener("SIGINT", forwardSignal);
  process.removeListener("SIGTERM", forwardSignal);
  if (signal) process.kill(process.pid, signal);
  else process.exitCode = code;
});
