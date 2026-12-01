import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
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
  "android_copy_paths_keep_device_separators_and_reject_host_prefixes",
  "relative_location_paths_reject_escape_and_ambiguous_syntax",
  "restricted_build_identity_enables_copy_commit_helper_support",
  "packaged_android_helper_materializes_outside_the_cargo_build_tree",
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

if (result.error) {
  throw new Error(`could not start the native Engine test suite: ${result.error.message}`);
}
if (result.signal) {
  throw new Error(`native Engine test suite ended after signal ${result.signal}`);
}
process.exitCode = result.status ?? 1;

if (restricted && process.exitCode === 0) {
  const opts = { cwd: repositoryRoot, env, encoding: "utf8", maxBuffer: 16 * 1024 * 1024 };
  const built = execFileSync("cargo", [
    "build", "--locked", "--manifest-path", manifestPath, "--bin", "emuchef",
    ...featureArgs[configuration], "--message-format=json",
  ], opts);
  const messages = built.trim().split("\n").map((line) => JSON.parse(line));
  const artifact = messages.find((entry) => entry.reason === "compiler-artifact" &&
    entry.target.name === "emuchef" && entry.executable);
  if (!artifact) throw new Error("restricted build did not report the Engine CLI artifact");
  const builtFiles = messages.find((entry) =>
    entry.reason === "build-script-executed" && entry.package_id === artifact.package_id);
  if (!builtFiles?.out_dir) throw new Error("restricted build did not report the helper outputs");
  const provenance = JSON.parse(execFileSync(artifact.executable, ["--engine-artifact-identity"], opts));
  const digest = (file) => createHash("sha256").update(readFileSync(file)).digest("hex");
  if (JSON.stringify(provenance.source) !== identityJson ||
      provenance.cliSha256 !== digest(artifact.executable) ||
      provenance.cargoLockSha256 !== digest(path.join(path.dirname(manifestPath), "Cargo.lock")) ||
      JSON.stringify(provenance.features) !== JSON.stringify(artifact.features) ||
      provenance.verifiedHelpers?.["aarch64-linux-android24"] !==
        digest(path.join(builtFiles.out_dir, "copy-commit-helper-aarch64")) ||
      provenance.verifiedHelpers?.["x86_64-linux-android24"] !==
        digest(path.join(builtFiles.out_dir, "copy-commit-helper-x86_64")) ||
      candidateIdentity() !== identityJson) {
    throw new Error("restricted Engine candidate provenance does not match the tested build");
  }
  const engineSourceTree = execFileSync("git", [
    "rev-parse", "HEAD:crates/emuchef-rust-backend",
  ], opts).trim();
  console.log(JSON.stringify({ ...provenance, engineSourceTree }));
}
