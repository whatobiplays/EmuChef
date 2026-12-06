import assert from "node:assert/strict";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

if (process.platform === "win32") {
  console.log("skip: the runner shim test requires a POSIX executable");
  process.exit(0);
}

const repositoryRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const temporary = mkdtempSync(path.join(os.tmpdir(), "native-engine-runner-test-"));
try {
  const cargoShim = path.join(temporary, "cargo");
  writeFileSync(cargoShim, "#!/bin/sh\nexit 0\n");
  chmodSync(cargoShim, 0o755);

  const result = spawnSync(
    process.execPath,
    [path.join(repositoryRoot, "tools/run-native-engine-tests.mjs"), "default"],
    {
      cwd: repositoryRoot,
      env: {
        ...process.env,
        PATH: `${temporary}${path.delimiter}${process.env.PATH ?? ""}`,
      },
      encoding: "utf8",
    },
  );
  const output = `${result.stdout ?? ""}${result.stderr ?? ""}`;
  assert.equal(result.status, 0, `ordinary config should pass its refusal suite:\n${output}`);
  assert.doesNotMatch(output, /did not execute/);

  const invocationLog = path.join(temporary, "cargo-invocations.jsonl");
  writeFileSync(
    cargoShim,
    [
      "#!/usr/bin/env node",
      'import { appendFileSync } from "node:fs";',
      "const args = process.argv.slice(2);",
      'appendFileSync(process.env.NATIVE_ENGINE_CARGO_LOG, JSON.stringify(args) + "\\n");',
      'const exactIndex = args.indexOf("--exact");',
      "if (exactIndex >= 0) {",
      "  const testName = args[exactIndex + 1];",
      '  process.stdout.write("test " + testName + " ... ok\\n\\n" + "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out\\n");',
      "}",
      "",
    ].join("\n"),
  );
  chmodSync(cargoShim, 0o755);
  const selected = spawnSync(
    process.execPath,
    [path.join(repositoryRoot, "tools/run-native-engine-tests.mjs"), "default"],
    {
      cwd: repositoryRoot,
      env: {
        ...process.env,
        NATIVE_ENGINE_CARGO_LOG: invocationLog,
        PATH: temporary + path.delimiter + (process.env.PATH ?? ""),
      },
      encoding: "utf8",
    },
  );
  const selectedOutput = (selected.stdout ?? "") + (selected.stderr ?? "");
  assert.equal(
    selected.status,
    0,
    "ordinary config should complete without simulated success workflows:\n" + selectedOutput,
  );
  const cargoCalls = readFileSync(invocationLog, "utf8")
    .trim()
    .split("\n")
    .map((line) => JSON.parse(line));
  assert.equal(cargoCalls.length, 1, "ordinary config should run only its refusal suite");
  const filterSeparator = cargoCalls[0].indexOf("--");
  assert.notEqual(filterSeparator, -1, "runner should pass test filters to cargo test");
  const testArguments = cargoCalls[0].slice(filterSeparator + 1);
  assert.ok(
    testArguments.includes("executor::copy_commit::windows_tests::"),
    "runner should select the Windows copy-commit regression for the Windows CI lane",
  );
  assert.ok(testArguments.includes("--skip"), "ordinary config must skip simulated CLI workflows");
assert.ok(
  !testArguments.includes(
    "engine::rom::tests::cli_root_options_collect_configured_roots_with_a_fixed_bound",
  ),
  "ordinary config should run the read-only CLI root-option test",
);
assert.ok(
  !testArguments.includes(
    "engine::rom::tests::cli_review_digest_is_stable_across_fresh_invocation_ids",
  ),
  "ordinary config should run the read-only CLI review-digest test",
);
assert.ok(
  !testArguments.includes(
    "engine::rom::tests::cli_add_and_update_admit_transfer_verify_settle_and_export_evidence",
  ),
  "ordinary config should run the matching-approval mutation-refusal branch",
);
  assert.ok(
    testArguments.includes(
      "engine::rom::tests::cli_reconciles_quiescent_pre_cleanup_disconnect_and_retains_remote_artifacts",
    ),
    "ordinary config must skip the restricted pre-cleanup reconciliation workflow",
  );
  assert.ok(!cargoCalls[0].includes("--exact"), "ordinary config must not invoke CLI workflows separately");
} finally {
  rmSync(temporary, { recursive: true, force: true });
}
