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
  assert.equal(result.status, 1, `runner should reject missing test output:\n${output}`);
  assert.match(output, /did not execute/);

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
    "runner should accept reported test execution:\n" + selectedOutput,
  );
  const cargoCalls = readFileSync(invocationLog, "utf8")
    .trim()
    .split("\n")
    .map((line) => JSON.parse(line));
  const filterSeparator = cargoCalls[0].indexOf("--");
  assert.notEqual(filterSeparator, -1, "runner should pass test filters to cargo test");
  assert.ok(
    cargoCalls[0]
      .slice(filterSeparator + 1)
      .includes("executor::copy_commit::windows_tests::"),
    "runner should select the Windows copy-commit regression for the Windows CI lane",
  );
} finally {
  rmSync(temporary, { recursive: true, force: true });
}
