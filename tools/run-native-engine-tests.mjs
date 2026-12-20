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
const stage = process.argv[3] ?? "test";
if (!new Set(["clippy", "test"]).has(stage)) {
  throw new Error(`unknown native Engine runner stage: ${stage}`);
}
const clippyFeatureArgs = {
  ...featureArgs,
  combined: ["--all-features"],
};

// Keep high-risk Engine admission and Setup Location handoff tests in each
// native matrix run. The product workflow runs the broader suite.
const testFilters = [
  "engine::",
  "owned_process::",
  "operation_fence::",
  "qualification_build::",
  "copy_commit_helper_tests::",
  "executor::copy_commit::windows_tests::",
  "real_apply_fails_closed_without_constructing_a_device",
  "real_sidecar_start_checks_engine_then_fails_closed",
  "dry_run_start_still_uses_existing_sidecar_validation",
  "direct_app_launch_checks_engine_then_fails_closed",
  "sidecar_cutoff_preserves_review_authoring_and_recovery_dispatch",
  "setup_location_lease_attempt_can_be_retired",
  "adb_probe_command_preserves_configured_adb_path",
  "android_copy_paths_keep_device_separators_and_reject_host_prefixes",
  "fake_setup_location_directory_reporting_maps_android_paths_under_the_host_root",
  "corroborated_parent_path_resolves_to_the_system_user_root",
  "a_failed_fresh_root_probe_removes_prior_setup_location_eligibility",
  "conflicting_fresh_authority_removes_prior_root_eligibility",
  "corroborated_observation_resolves_nested_setup_location_binding",
  "failed_or_unexpected_root_probe_results_leave_the_parent_ineligible",
  "parent_path_probe_requires_unambiguous_system_user_and_mounted_rw_evidence",
  "parent_root_probe_rejects_ambiguous_emulated_sources_in_any_order",
  "adopted_primary_with_conflicting_system_user_reports_fails_closed_in_any_order",
  "adopted_primary_rejects_conflicting_user_association_in_any_order",
  "named_system_user_authority_rejects_conflicting_user_association_in_any_order",
  "setup_location_writer_scope_uses_android_path_domain_and_rebuilds_missing_suffix",
  "raw_storage_authority::",
  "legacy_storage_manager_sections_still_parse",
  "repeated_records_differing_only_in_presentation_fields_are_accepted",
  "setup_destination_predicate_tests::",
  "setup_location_public_review::",
  "fake_setup_directory_preserves_host_scope_in_ordered_review",
  "fake_setup_recheck_requires_the_reviewed_host_scope",
  "unrelated_removable_and_adopted_volumes_do_not_block_system_user_root",
  "adopted_primary_storage_never_uses_the_parent_path_probe",
  "setup_location_verification_rejects_changed_continuity_before_root_access",
  "copy_commit_path_binding_validates_android_components_in_posix_domain",
  "shared_copy_commit_binding_checks_shell_uid_and_reviewed_sdcard_alias_chain",
  "setup_location_created_directory_prefix_requires_matching_missing_suffix",
  "android_setup_destination_path_tests::",
  "canonical_path_from_binding_tests::",
  "setup_location_review_action_hides_physical_binding_and_shows_creation_effect",
  "setup_location_review_action_rejects_an_unmatched_destination",
  "copy_review_sanitizes_mixed_setup_and_legacy_shared_destinations",
  "legacy_shared_alias_review_rejects_canonical_path_leaks",
  "case_variant_primary_storage_prefixes_fail_closed_in_any_order",
  "destination_path_is_a_nested_android_string_with_spaces",
  "relative_location_paths_reject_escape_and_ambiguous_syntax",
  "restricted_build_identity_enables_copy_commit_helper_support",
  "packaged_android_helper_materializes_outside_the_cargo_build_tree",
  "restricted_shell_effect_checks_identity_in_the_same_invocation",
  "restricted_stream_rejects_same_serial_reselection_before_overwriting_target",
  "missing_remote_quiescence_keeps_cleanup_unresolved",
];
const cliWorkflowTestNames = [
  "engine::rom::tests::cli_root_options_collect_configured_roots_with_a_fixed_bound",
  "engine::rom::tests::cli_review_digest_is_stable_across_fresh_invocation_ids",
  "engine::rom::tests::cli_add_and_update_admit_transfer_verify_settle_and_export_evidence",
  "engine::rom::tests::cli_settles_authenticated_pre_ready_exit_and_admits_a_following_operation",
  "engine::rom::tests::cli_settles_quiescent_partial_add_and_admits_a_fresh_add",
  "engine::rom::tests::cli_settles_legacy_v1_partial_add_and_admits_a_fresh_add",
  "engine::rom::tests::cli_retains_an_unresolved_obligation_after_disconnect_post_dispatch",
  "engine::rom::tests::cli_guided_workflow_reports_terminal_outcome_and_exports_evidence",
  "engine::rom::tests::cli_rejects_transport_drift_after_a_successful_review",
  "engine::rom::tests::cli_reconciles_quiescent_pre_cleanup_disconnect_and_retains_remote_artifacts",
];
const ordinaryCliRefusalTestName =
  "engine::rom::tests::cli_add_and_update_admit_transfer_verify_settle_and_export_evidence";
const cliReadOnlyTestNames = new Set([
  "engine::rom::tests::cli_root_options_collect_configured_roots_with_a_fixed_bound",
  "engine::rom::tests::cli_review_digest_is_stable_across_fresh_invocation_ids",
]);
if (process.platform !== "win32") {
  testFilters.push("adb_remote_shell_preserves_the_complete_root_probe_script");
  testFilters.push("adb_remote_shell_rejects_a_missing_system_user_directory");
}

const repositoryRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const manifestPath = path.join(repositoryRoot, "crates/emuchef-rust-backend/Cargo.toml");
const restricted = configuration === "restricted-candidate";
const runExactCliWorkflows = restricted && process.platform !== "win32";
if (restricted) {
  cliWorkflowTestNames.push(
    "engine::rom::tests::cli_physical_konkr_update_publishes_union_settles_and_reconciles_without_approval",
    "engine::rom::tests::cli_physical_konkr_update_rejects_qemu_authority_drift_at_mutation_stages",
    "engine::rom::tests::cli_reports_verified_transfer_when_remote_cleanup_remains_pending",
    "engine::rom::tests::engine_cancellation_during_file_transfer_stops_later_mutation_dispatch",
    "engine::rom::tests::cli_refuses_mutation_when_service_authority_changes_at_each_stage",
    "engine::rom::tests::cli_blocks_mutation_when_configured_runtime_root_has_a_legacy_marker",
    "engine::rom::tests::cli_excludes_competing_reconciliation_and_recovers_a_quiescent_stale_owner",
    "engine::rom::tests::cli_keeps_obligations_unresolved_when_lock_or_terminal_evidence_is_ambiguous",
    "engine::rom::tests::cli_preserves_replacement_owner_and_rejects_reused_process_identity",
    "engine::rom::tests::cli_rejects_cleanup_acknowledgment_from_another_owner",
  );
}
if (runExactCliWorkflows) {
  // The exact pass verifies that each of these cases ran. Keep them out of the broad pass.
  for (const testName of cliWorkflowTestNames) {
    testFilters.push("--skip", testName);
  }
} else if (!restricted) {
  for (const testName of cliWorkflowTestNames) {
    if (cliReadOnlyTestNames.has(testName) || testName === ordinaryCliRefusalTestName) {
      continue;
    }
    testFilters.push("--skip", testName);
  }
}
const candidateIdentity = () =>
  JSON.stringify(buildMaterialIdentity({ repoRoot: repositoryRoot, requireClean: true }));
const env = { ...process.env };
delete env.EMU_CHEF_RESTRICTED_EXECUTION_BUILD_IDENTITY;
const identityJson = restricted ? candidateIdentity() : undefined;
if (restricted) {
  env.EMU_CHEF_RESTRICTED_EXECUTION_BUILD_IDENTITY = identityJson;
}

if (stage === "clippy") {
  const checked = spawnSync(
    "cargo",
    [
      "clippy",
      "--locked",
      "--manifest-path",
      manifestPath,
      "--all-targets",
      ...clippyFeatureArgs[configuration],
      "--",
      "-D",
      "warnings",
    ],
    {
      cwd: repositoryRoot,
      env,
      stdio: "inherit",
    },
  );
  if (checked.error) {
    throw new Error(`could not start native Engine Clippy: ${checked.error.message}`);
  }
  if (checked.signal) {
    throw new Error(`native Engine Clippy ended after signal ${checked.signal}`);
  }
  process.exit(checked.status ?? 1);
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

if (runExactCliWorkflows && process.exitCode === 0) {
  for (const testName of cliWorkflowTestNames) {
    const checked = spawnSync(
      "cargo",
      [
        "test",
        "--locked",
        "--manifest-path",
        manifestPath,
        "--lib",
        ...featureArgs[configuration],
        "--",
        "--exact",
        testName,
        "--nocapture",
      ],
      {
        cwd: repositoryRoot,
        env,
        encoding: "utf8",
        maxBuffer: 16 * 1024 * 1024,
      },
    );
    const output = `${checked.stdout ?? ""}${checked.stderr ?? ""}`;
    process.stdout.write(checked.stdout ?? "");
    process.stderr.write(checked.stderr ?? "");
    if (
      checked.error ||
      checked.signal ||
      checked.status !== 0 ||
      !output.includes(`test ${testName} ... ok`) ||
      !output.includes("1 passed; 0 failed")
    ) {
      process.stderr.write(
        `native Engine configuration ${configuration} did not execute ${testName}\n`,
      );
      process.exitCode = checked.status === 0 ? 1 : (checked.status ?? 1);
      break;
    }
  }
}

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
