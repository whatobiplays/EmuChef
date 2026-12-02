// Capture the exact Cargo arguments chosen by the native runner for this checkout.
const cp = require("node:child_process");
cp.spawnSync = (program, args) => {
  if (program !== "cargo" || args[0] !== "test") throw Error("Unexpected runner invocation");
  process.stdout.write(JSON.stringify(args));
  return { status: 0 };
};
require("node:module").syncBuiltinESMExports();
