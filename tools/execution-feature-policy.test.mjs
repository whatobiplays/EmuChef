import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const root = new URL("../", import.meta.url);
const read = (file) => readFileSync(new URL(file, root), "utf8");
const matrix = read(".github/workflows/emuchef-execution-feature-matrix.yml");
const retirement = read(".github/workflows/emuchef-macos-qualification.yml");

// Application files still contribute to identity and fixture checks. Only the
// execution paths must be independent of GUI build tools and app dependencies.
const guiCommand = /apps\/(?:emuchef-app|config-editor)\/|src-tauri|frozen-client\.mjs|\b(?:npm|npx|tauri|vite|vitest)\b|TAURI_CONFIG/;

test("automatic and manual qualification run without GUI commands", () => {
  for (const workflow of [matrix, retirement]) {
    assert.match(workflow, /^permissions:\n  contents: read$/m);
    assert.match(workflow, /^  workflow_dispatch:$/m);
    const jobs = workflow.split("\njobs:\n")[1];
    assert.doesNotMatch(jobs, guiCommand);
    assert.doesNotMatch(jobs, /--release\b|--profile release\b|actions\/upload-artifact/);
    assert.doesNotMatch(jobs, /actions\/(?:checkout|setup-node|setup-java)@v4|android-actions\/setup-android@v3/);
    assert.match(jobs, /actions\/checkout@v7/);
    assert.match(jobs, /actions\/setup-node@v7/);
  }
  assert.match(retirement, /node --test scripts\/worktree-cleanup\*\.test\.mjs/);
  assert.match(retirement, /node scripts\/check-python-runtime-retirement\.mjs/);
  assert.match(matrix, /^name: EmuChef execution feature matrix$/m);
  assert.match(matrix, /cargo test --locked --manifest-path crates\/emuchef-rust-backend\/Cargo\.toml/);
  assert.match(matrix, /node --test tools\/execution-feature-policy\.test\.mjs/);
  assert.match(matrix, /node tools\/run-native-engine-tests\.test\.mjs/);
  for (const stage of ["clippy", "test"]) {
    assert.ok(matrix.includes('run: node tools/run-native-engine-tests.mjs "$CONFIGURATION" ' + stage));
  }
  assert.match(matrix, /actions\/setup-java@v5/);
  assert.match(matrix, /android-actions\/setup-android@v4/);
  assert.match(matrix, /android-qualification-fixture:[\s\S]*?checkout@v7\s+with:\s+lfs: true/);
  assert.match(matrix, /node tools\/phase-6c-fixture\.mjs\s+--apk/);
  assert.match(matrix, /bash scripts\/build-phase-6c-android-fixture\.sh[\s\S]+&& node tools\/phase-6c-fixture\.mjs --semantic-only/);
});

test("both pull requests and main pushes cover Engine and qualification inputs", () => {
  const [pull, push] = matrix.split("\n  workflow_dispatch:")[0].split("\n  push:");
  assert.match(pull, /^  pull_request:$/m);
  assert.match(push, /branches:\s+- main/);
  for (const event of [pull, push]) {
    for (const path of [
      "Makefile", "authored/**", "crates/emuchef-rust-backend/**",
      "apps/emuchef-app/**", "apps/config-editor/package.json", "apps/config-editor/scripts/**",
      "scripts/frozen-client.mjs", "tools/execution-feature-policy.test.mjs",
      "tools/run-native-engine-tests.mjs", "tools/run-native-engine-tests.test.mjs",
      "docs/manual/phase-6c-1-non-root-executor-qualification.md",
      "scripts/build-phase-6c-android-fixture.sh", "tools/phase-6c-fixture.mjs",
      "tools/phase-6c-fixture.test.mjs", "tests/fixtures/phase-6c/non-root/**",
      "tools/phase-6d6-*", "tools/device-qualification*",
      ".github/workflows/emuchef-execution-feature-matrix.yml",
    ]) assert.ok(event.includes('      - "' + path + '"'), path);
  }
});

test("ordinary build and test use the standalone backend with execution disabled by default", () => {
  assert.match(read("crates/emuchef-rust-backend/Cargo.toml"), /^\[features\]\s+default = \[\]$/m);
  const commands = execFileSync("make", ["-n", "build", "test"], {
    cwd: fileURLToPath(root), encoding: "utf8",
  });
  assert.doesNotMatch(commands, guiCommand);
  assert.doesNotMatch(commands, /--features|--all-features|--ignored/);
  for (const action of ["build", "test"]) {
    assert.ok(commands.includes("cargo " + action + " --locked --manifest-path crates/emuchef-rust-backend/Cargo.toml"));
  }
  assert.doesNotMatch(read("tools/device-qualification.test.mjs"), /rust_candidate_interop_fixture|TAURI_CONFIG/);
});

test("GUI package commands refuse execution and leave recovery and retirement accessible", () => {
  for (const app of ["emuchef-app", "config-editor"]) {
    const { scripts } = JSON.parse(read("apps/" + app + "/package.json"));
    assert.match(scripts["check:python-runtime-retirement"], /check-python-runtime-retirement\.mjs/);
    const recovery = "device-qualification:retroarch-config-create:release-state";
    if (app === "emuchef-app") assert.equal(scripts[recovery], "node scripts/qualification-state.mjs");
    for (const [name, command] of Object.entries(scripts)) {
      if (name === "check:python-runtime-retirement" || (app === "emuchef-app" && name === recovery)) continue;
      assert.equal(command, "node ../../scripts/frozen-client.mjs", name);
    }
  }
});

test("frozen launchers refuse direct and symlink execution but allow imports", (t) => {
  const directory = mkdtempSync(join(tmpdir(), "frozen-client-"));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const importer = join(directory, "importer.mjs");
  writeFileSync(importer, "await import(process.argv[2]);");
  for (const file of [
    "scripts/frozen-client.mjs",
    "apps/emuchef-app/scripts/run-device-qualification.mjs",
    "apps/emuchef-app/scripts/verify-qualification-sidecar.mjs",
    "apps/config-editor/scripts/verify-macos-release.mjs",
  ]) {
    const url = new URL(file, root);
    const link = join(directory, file.split("/").at(-1));
    symlinkSync(fileURLToPath(url), link, "file");
    for (const entry of [fileURLToPath(url), link]) {
      const result = spawnSync(process.execPath, [entry], { encoding: "utf8" });
      assert.equal(result.status, 1, entry);
      assert.match(result.stderr, /GUI command unavailable/, entry);
    }
    execFileSync(process.execPath, [importer, url.href]);
  }
});
