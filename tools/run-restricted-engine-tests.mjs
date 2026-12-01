import { spawnSync } from "node:child_process";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { buildMaterialIdentity } from "./device-qualification.mjs";

/** Runs the backend suite with a restricted identity and checks it stays unchanged. */
const repositoryRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const manifestPath = path.join(repositoryRoot, "crates/emuchef-rust-backend/Cargo.toml");
const identityBefore = buildMaterialIdentity({ repoRoot: repositoryRoot, requireClean: true });
const identityJson = JSON.stringify(identityBefore);

const result = spawnSync(
  "cargo",
  [
    "test",
    "--locked",
    "--manifest-path",
    manifestPath,
    "--no-default-features",
    "--features",
    "real-execution",
  ],
  {
    cwd: repositoryRoot,
    env: {
      ...process.env,
      EMU_CHEF_RESTRICTED_EXECUTION_BUILD_IDENTITY: identityJson,
    },
    stdio: "inherit",
  },
);

const identityAfter = buildMaterialIdentity({ repoRoot: repositoryRoot, requireClean: true });
if (JSON.stringify(identityAfter) !== identityJson) {
  throw new Error("restricted backend tests changed the candidate build identity");
}

if (result.error) {
  throw new Error(`could not start the restricted backend test suite: ${result.error.message}`);
}
if (result.signal) {
  throw new Error(`restricted backend test suite ended after signal ${result.signal}`);
}
process.exitCode = result.status ?? 1;
