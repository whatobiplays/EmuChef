import { spawnSync } from "node:child_process";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { buildMaterialIdentity } from "./device-qualification.mjs";

const featureArgs = {
  default: [],
  "real-execution": ["--no-default-features", "--features", "real-execution"],
  "android-copy-commit-helper": ["--no-default-features", "--features", "android-copy-commit-helper"],
  combined: ["--no-default-features", "--features", "real-execution,android-copy-commit-helper"],
  "restricted-candidate": ["--no-default-features", "--features", "real-execution"],
};
const configuration = process.argv[2];
if (!Object.hasOwn(featureArgs, configuration)) {
  throw new Error(`unknown native Engine test configuration: ${configuration}`);
}

// These exercise Engine admission, recovery, process ownership, and the entry
// points that depend on them. The product workflow runs the broader suite.
const testFilters = [
  "engine::",
  "owned_process::",
  "operation_fence::",
  "qualification_build::",
  "copy_commit_helper_tests::",
  "real_apply_fails_closed_without_constructing_a_device",
  "real_sidecar_start_checks_engine_then_fails_closed",
  "dry_run_start_still_uses_existing_sidecar_validation",
  "direct_app_launch_checks_engine_then_fails_closed",
  "sidecar_cutoff_preserves_review_authoring_and_recovery_dispatch",
  "setup_location_lease_attempt_can_be_retired",
  "adb_probe_command_preserves_configured_adb_path",
  "restricted_build_identity_enables_copy_commit_helper_support",
  "restricted_shell_effect_checks_identity_in_the_same_invocation",
  "restricted_stream_rejects_same_serial_reselection_before_overwriting_target",
  "missing_remote_quiescence_keeps_cleanup_unresolved",
];

const repositoryRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const manifestPath = path.join(repositoryRoot, "crates/emuchef-rust-backend/Cargo.toml");
const restricted = configuration === "restricted-candidate";
const candidateIdentity = () =>
  JSON.stringify(buildMaterialIdentity({ repoRoot: repositoryRoot, requireClean: true }));
const env = { ...process.env };
delete env.EMU_CHEF_RESTRICTED_EXECUTION_BUILD_IDENTITY;
const identityJson = restricted ? candidateIdentity() : undefined;
if (restricted) {
  env.EMU_CHEF_RESTRICTED_EXECUTION_BUILD_IDENTITY = identityJson;
}

const result = spawnSync(
  "cargo",
  [
    "test",
    "--locked",
    "--manifest-path",
    manifestPath,
    "--lib",
    ...featureArgs[configuration],
    "--",
    ...testFilters,
  ],
  {
    cwd: repositoryRoot,
    env,
    stdio: "inherit",
  },
);

if (restricted && candidateIdentity() !== identityJson) {
  throw new Error("restricted backend tests changed the candidate build identity");
}

if (result.error) {
  throw new Error(`could not start the native Engine test suite: ${result.error.message}`);
}
if (result.signal) {
  throw new Error(`native Engine test suite ended after signal ${result.signal}`);
}
process.exitCode = result.status ?? 1;
