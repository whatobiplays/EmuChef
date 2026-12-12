import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import os from "node:os";
import path from "node:path";
import { after, test } from "node:test";
import { fileURLToPath } from "node:url";

import { buildMaterialIdentity } from "./device-qualification.mjs";

if (process.platform === "win32") {
  console.log("skip: the runner shim test requires a POSIX executable");
  process.exit(0);
}

const repositoryRoot = fileURLToPath(new URL("..", import.meta.url));
const temporary = mkdtempSync(path.join(os.tmpdir(), "native-engine-runner-test-"));
after(() => rmSync(temporary, { recursive: true, force: true }));

const fixtureRoot = path.join(temporary, "repository");
const runner = "tools/run-native-engine-tests.mjs";
const cargoLock = "crates/emuchef-rust-backend/Cargo.lock";
for (const file of [
  runner,
  "tools/device-qualification.mjs",
  "tools/device-qualification-execution-report.mjs",
  "docs/testing/device-qualification/execution-report.schema.json",
  "apps/emuchef-app/package.json",
  cargoLock,
]) {
  const destination = path.join(fixtureRoot, file);
  mkdirSync(path.dirname(destination), { recursive: true });
  copyFileSync(path.join(repositoryRoot, file), destination);
}

function git(...args) {
  return execFileSync("git", args, { cwd: fixtureRoot, stdio: "pipe" });
}

git("init", "--quiet");
git("add", ".");
git(
  "-c", "user.name=Runner Fixture",
  "-c", "user.email=fixture@example.invalid",
  "-c", "commit.gpgsign=false",
  "-c", "core.hooksPath=/dev/null",
  "commit", "--quiet", "-m", "Create runner fixture",
);

const invocationLog = path.join(temporary, "cargo-invocations.jsonl");
const identityLog = path.join(temporary, "cargo-identities.txt");
const cli = path.join(temporary, "emuchef");
const armHelper = path.join(temporary, "copy-commit-helper-aarch64");
const x64Helper = path.join(temporary, "copy-commit-helper-x86_64");
const windowsPlatform = path.join(temporary, "windows-platform.mjs");
writeFileSync(windowsPlatform, 'Object.defineProperty(process, "platform", { value: "win32" });\n');
writeFileSync(cli, '#!/bin/sh\nprintf "%s\\n" "$NATIVE_ENGINE_ARTIFACT_PROVENANCE"\n', { mode: 0o755 });
writeFileSync(armHelper, "ARM64 fixture helper");
writeFileSync(x64Helper, "x86-64 fixture helper");
const digest = (file) => createHash("sha256").update(readFileSync(file)).digest("hex");
const provenance = {
  source: buildMaterialIdentity({ repoRoot: fixtureRoot, requireClean: true }),
  cliSha256: digest(cli),
  cargoLockSha256: digest(path.join(fixtureRoot, cargoLock)),
  features: ["real-execution"],
  verifiedHelpers: {
    "aarch64-linux-android24": digest(armHelper),
    "x86_64-linux-android24": digest(x64Helper),
  },
};

writeFileSync(path.join(temporary, "cargo"), `#!/usr/bin/env node
import { appendFileSync, writeFileSync } from "node:fs";
import path from "node:path";

const args = process.argv.slice(2);
const scenario = process.env.NATIVE_ENGINE_CARGO_SCENARIO;
appendFileSync(process.env.NATIVE_ENGINE_CARGO_LOG, JSON.stringify(args) + "\\n");
appendFileSync(process.env.NATIVE_ENGINE_CARGO_IDENTITY_LOG,
  (process.env.EMU_CHEF_RESTRICTED_EXECUTION_BUILD_IDENTITY ?? "<unset>") + "\\n");

if (args[0] === "clippy") {
  if (scenario === "failed clippy") process.exitCode = 101;
} else if (args[0] === "build") {
  const executable = process.env.NATIVE_ENGINE_FIXTURE_CLI;
  const messages = [
    { reason: "compiler-artifact", package_id: "fixture", target: { name: "emuchef" },
      executable, features: ["real-execution"] },
    { reason: "build-script-executed", package_id: "fixture", out_dir: path.dirname(executable) },
  ];
  console.log(messages.map((message) => JSON.stringify(message)).join("\\n"));
} else if (!args.includes("--exact")) {
  if (scenario === "failed broad pass") process.exitCode = 101;
} else if (scenario === "missing exact test") {
  console.log("test result: ok. 0 passed; 0 failed; 0 ignored");
} else {
  const name = scenario === "wrong exact test"
    ? "unexpected_test"
    : args[args.indexOf("--exact") + 1];
  writeFileSync(1, "test " + name + " ... ok\\n" + "test result: ok. 1 passed; 0 failed; 0 ignored\\n");
  if (scenario === "interrupted exact invocation") process.kill(process.pid, "SIGTERM");
  if (scenario === "failed exact test") process.exitCode = 101;
}
`, { mode: 0o755 });

function runRunner(configuration, {
  scenario = "",
  simulateWindows = false,
  stage = "test",
} = {}) {
  writeFileSync(invocationLog, "");
  writeFileSync(identityLog, "");
  const nodeArgs = simulateWindows ? ["--import", windowsPlatform] : [];
  const result = spawnSync(process.execPath, [...nodeArgs, runner, configuration, stage], {
    cwd: fixtureRoot,
    env: {
      ...process.env,
      NATIVE_ENGINE_CARGO_LOG: invocationLog,
      NATIVE_ENGINE_CARGO_IDENTITY_LOG: identityLog,
      NATIVE_ENGINE_CARGO_SCENARIO: scenario,
      NATIVE_ENGINE_FIXTURE_CLI: cli,
      NATIVE_ENGINE_ARTIFACT_PROVENANCE: JSON.stringify(provenance),
      EMU_CHEF_RESTRICTED_EXECUTION_BUILD_IDENTITY: "inherited identity sentinel",
      PATH: temporary + path.delimiter + (process.env.PATH ?? ""),
    },
    encoding: "utf8",
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  const output = result.stdout + result.stderr;
  const calls = readFileSync(invocationLog, "utf8").split("\n").filter(Boolean)
    .map((line) => JSON.parse(line));
  const identities = readFileSync(identityLog, "utf8").split("\n").filter(Boolean);
  return { status: result.status, output, calls, identities };
}

const excludedTests = (args) => args.flatMap((argument, index) =>
  argument === "--skip" ? [args[index + 1]] : []);
const exactTests = (args) => args.flatMap((argument, index) =>
  argument === "--exact" ? [args[index + 1]] : []);

for (const [configuration, expectedFeatureArgs] of [
  ["default", []],
  ["real-execution", ["--no-default-features", "--features", "real-execution"]],
  ["android-copy-commit-helper", ["--no-default-features", "--features", "android-copy-commit-helper"]],
  ["combined", ["--all-features"]],
]) {
  test(`${configuration} runs strict Clippy as a separate all-target stage`, () => {
    const { status, output, calls, identities } = runRunner(configuration, { stage: "clippy" });
    assert.equal(status, 0, output);
    assert.equal(calls.length, 1);
    assert.equal(calls[0][0], "clippy");
    assert.ok(calls[0].includes("--all-targets"));
    assert.ok(calls[0].includes("-D") && calls[0].includes("warnings"));
    assert.deepEqual(calls[0].slice(calls[0].indexOf("--all-targets") + 1,
      calls[0].indexOf("--")), expectedFeatureArgs);
    assert.deepEqual(identities, ["<unset>"]);
  });
}

test("restricted Clippy receives a clean candidate identity without running tests", () => {
  const { status, output, calls, identities } = runRunner("restricted-candidate", {
    stage: "clippy",
  });
  assert.equal(status, 0, output);
  assert.equal(calls.length, 1);
  assert.equal(calls[0][0], "clippy");
  assert.deepEqual(identities, [JSON.stringify(provenance.source)]);
});

test("a Clippy failure stops before behavioral tests and artifact verification", () => {
  const { status, output, calls } = runRunner("default", {
    scenario: "failed clippy",
    stage: "clippy",
  });
  assert.equal(status, 101, output);
  assert.equal(calls.length, 1);
  assert.equal(calls[0][0], "clippy");
});

for (const configuration of ["default", "real-execution", "android-copy-commit-helper", "combined"]) {
  test(`${configuration} runs ordinary refusal and read-only cases in the broad pass`, () => {
    const { status, output, calls } = runRunner(configuration);
    assert.equal(status, 0, output);
    assert.equal(calls.length, 1);
    const [broad] = calls;
    assert.deepEqual(exactTests(broad), []);
    assert.ok(broad.includes("engine::"));
    const excluded = excludedTests(broad);
    for (const name of [
      "cli_root_options_collect_configured_roots_with_a_fixed_bound",
      "cli_review_digest_is_stable_across_fresh_invocation_ids",
      "cli_add_and_update_admit_transfer_verify_settle_and_export_evidence",
    ]) {
      assert.ok(!excluded.includes(`engine::rom::tests::${name}`), name);
    }
    assert.ok(excluded.includes(
      "engine::rom::tests::cli_reconciles_quiescent_pre_cleanup_disconnect_and_retains_remote_artifacts",
    ));
  });
}

test("restricted Unix runs each required CLI case only in the individually checked pass", () => {
  const { status, output, calls } = runRunner("restricted-candidate");
  assert.equal(status, 0, output);
  const [broad, ...following] = calls;
  const build = following.pop();
  const exact = following.flatMap(exactTests);
  assert.equal(following.length, 20);
  assert.equal(new Set(exact).size, 20);
  for (const testName of [
    "engine::rom::tests::cli_physical_konkr_update_publishes_union_settles_and_reconciles_without_approval",
    "engine::rom::tests::cli_physical_konkr_update_rejects_qemu_authority_drift_at_mutation_stages",
  ]) {
    assert.ok(exact.includes(testName), testName);
  }
  assert.deepEqual(exactTests(broad), []);
  assert.deepEqual(excludedTests(broad), exact);
  for (const selector of [
    "engine::", "owned_process::", "operation_fence::", "qualification_build::",
    "copy_commit_helper_tests::", "executor::copy_commit::windows_tests::", "raw_storage_authority::",
  ]) {
    assert.ok(broad.includes(selector), selector);
  }
  assert.equal(build[0], "build");
  assert.match(output, /"engineSourceTree":/);
});

test("a platform without the exact pass does not receive restricted bulk exclusions", () => {
  const { status, output, calls } = runRunner("restricted-candidate", {
    simulateWindows: true,
  });
  assert.equal(status, 0, output);
  assert.equal(calls.length, 2);
  assert.deepEqual(excludedTests(calls[0]), []);
  assert.ok(calls[0].includes("executor::copy_commit::windows_tests::"));
  assert.equal(calls[1][0], "build");
});

for (const scenario of [
  "missing exact test", "wrong exact test", "failed exact test", "interrupted exact invocation",
]) {
  test(`${scenario} stops restricted qualification before artifact verification`, () => {
    const { status, output, calls } = runRunner("restricted-candidate", { scenario });
    assert.notEqual(status, 0, output);
    assert.match(output, /did not execute/);
    assert.equal(calls.length, 2);
    assert.equal(exactTests(calls[1]).length, 1);
  });
}

test("failed broad pass stops restricted qualification before exact tests or artifact verification", () => {
  const { status, output, calls } = runRunner("restricted-candidate", { scenario: "failed broad pass" });
  assert.equal(status, 101, output);
  assert.equal(calls.length, 1);
  assert.deepEqual(exactTests(calls[0]), []);
});
