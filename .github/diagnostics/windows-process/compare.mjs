import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const candidate = "c552399edf9e9f2736f18f3c1d9cc4541f8fcdb5";
const baseline = "f422e6ef5b97134e464bead206ddfa3d6617ecdb";
const file = "crates/emuchef-rust-backend/src/owned_process_windows.rs";
const test = "owned_process::windows_process::tests::creation_assigns_the_job_and_inherits_only_listed_standard_handles";
const workspace = process.env.GITHUB_WORKSPACE;
const source = path.join(workspace, "source");
const evidence = path.join(workspace, "observations");
const scripts = path.dirname(fileURLToPath(import.meta.url));
const build = path.join(process.env.RUNNER_TEMP, "controlled-process-build");
const patch = path.join(process.env.RUNNER_TEMP, "child-output.patch");
const threads = os.availableParallelism();
const env = { ...process.env, CARGO_TARGET_DIR: build, RUST_TEST_THREADS: String(threads) };
delete env.EMU_CHEF_RESTRICTED_EXECUTION_BUILD_IDENTITY;
mkdirSync(evidence);
const digest = (bytes) => createHash("sha256").update(bytes).digest("hex");
const json = (name, value) => writeFileSync(path.join(evidence, name), JSON.stringify(value, null, 2));
const captured = (cmd, args) => spawnSync(cmd, args, { cwd: source, env, maxBuffer: 80 * 1024 * 1024 });
const string = (bytes) => bytes.toString("utf8");
function read(cmd, args) {
  const p = captured(cmd, args);
  if (p.error || p.status !== 0) throw Error([cmd, ...args, p.error ?? string(p.stderr)].join(" "));
  return string(p.stdout).trim();
}
const git = (...args) => read("git", args);
const rawPatch = captured("git", ["-C", path.join(workspace, "control"), "cat-file", "blob", "HEAD:.github/diagnostics/windows-process/child-output.patch"]);
if (rawPatch.status !== 0 || digest(rawPatch.stdout) !== "26ed801e9239ecd94a0c80d2f643676ab2b220564552e7401eeda580e15fe253") throw Error("Patch bytes differ");
writeFileSync(patch, rawPatch.stdout);
const toolchain = read("rustc", ["-vV"]);
if (!toolchain.includes("20ddd01716a87c0fcf06ae4752d85a4abc15bcdf") || process.arch !== "x64" || process.platform !== "win32") {
  throw Error("Unexpected Rust toolchain or host: " + toolchain);
}
const environment = {
  runner: env.RUNNER_NAME, image: env.ImageOS, imageVersion: env.ImageVersion, arch: process.arch,
  osVersion: os.version(), kernel: os.release(), parallelism: threads, cpuCount: os.cpus().length,
  rust: toolchain, cargo: read("cargo", ["-V"]), node: process.version, workflow: env.GITHUB_SHA,
  rustTestThreads: env.RUST_TEST_THREADS, cargoIncremental: env.CARGO_INCREMENTAL, targetDir: build,
  cache: "No Actions build cache; same initially empty target path for each source, reused only for that source.",
  patchSha256: digest(readFileSync(patch)), patchGitBlob: git("hash-object", "--path=patch", patch),
};
json("environment.json", environment);
console.log(environment);
let revision;
let indexTree;
let anyFailure = false;
const summaries = [];
function selectSource(sha) {
  if (revision === sha) return;
  if (revision) {
    git("restore", "--staged", "--worktree", "--", file);
    if (existsSync(build)) renameSync(build, build + "-" + revision);
  }
  git("checkout", "--detach", sha);
  if (git("status", "--porcelain") || git("rev-parse", "HEAD") !== sha || git("rev-parse", "HEAD:" + file) !== "be361dae1ee0b4e6f53b45478a66e5f547d1e4fe") throw Error("Source mismatch");
  git("apply", "--cached", "--whitespace=error", patch);
  git("restore", "--worktree", "--", file);
  git("diff", "--exit-code", "--", file);
  if (git("diff", "--cached", "--name-only") !== file || git("rev-parse", ":" + file) !== "e11d76237971d1e499489e103d6a30915e0d3667") throw Error("Diagnostic patch mismatch");
  indexTree = git("write-tree");
  if (existsSync(build + "-" + sha)) renameSync(build + "-" + sha, build);
  revision = sha;
}
function nativeArgs(feature) {
  const args = JSON.parse(read(process.execPath, ["--require", path.join(scripts, "capture-selection.cjs"), "tools/run-native-engine-tests.mjs", feature]));
  const delimiter = args.indexOf("--");
  if (delimiter < 0 || !args.slice(delimiter+1).includes("owned_process::")) throw Error("Unexpected native test selection");
  return { buildArgs: args.slice(0, delimiter), filters: args.slice(delimiter+1) };
}
function run(label, sha, feature, selection, count = threads) {
  selectSource(sha);
  const native = nativeArgs(feature);
  const filter = selection ?? native.filters;
  const prepare = [...native.buildArgs, "--no-run", "--message-format=json"];
  const artifacts = read("cargo", prepare).split(/\r?\n/).map(line => JSON.parse(line));
  const bins = artifacts.filter(a => a.reason === "compiler-artifact" && a.executable && a.target.kind.includes("lib") && a.profile.test);
  if (bins.length !== 1) throw Error("Expected exactly one backend libtest executable");
  const exe = bins[0].executable;
  const before = digest(readFileSync(exe));
  const flags = [...filter, "--test-threads=" + count, "--show-output"];
  const args = [...native.buildArgs, "--", ...flags];
  const roster = read(exe, [...filter, "--list"]).split(/\r?\n/).filter(line => line.endsWith(": test")).map(line => line.slice(0, -6));
  if (!roster.includes(test)) throw Error("The ownership test was not selected");
  const record = { label, source: sha, sourceTree: git("rev-parse", "HEAD^{tree}"), instrumentedTree: indexTree,
    feature, testThreads: count, rustTestThreads: env.RUST_TEST_THREADS, prepare, command: ["cargo", ...args],
    executable: exe, sha256: before, nativeFilters: native.filters, roster };
  json(label + ".json", record);
  console.log("Running", label, sha, feature, "threads", count, "selected", roster.length, "sha256", before);
  const result = captured("cargo", args);
  if (result.error) throw result.error;
  writeFileSync(path.join(evidence, label + ".stdout"), result.stdout);
  writeFileSync(path.join(evidence, label + ".stderr"), result.stderr);
  const out = string(result.stdout).replaceAll("\r\n", "\n");
  const pass = out.includes("test " + test + " ... ok");
  const fail = out.includes("test " + test + " ... FAILED");
  const statusLine = out.match(/child status: (Some\(-?\d+\)|None)/);
  const start = statusLine?.index;
  const excerpt = start === undefined ? "" : out.slice(start).split(/\n(?:  left:|note:|failures:|successes:|test result: (?:ok|FAILED)\. (?:\d{2,}|1) passed; .*?filtered out; finished in .*?\n\nerror:)/)[0].slice(0, 3200);
  Object.assign(record, { afterSha256: digest(readFileSync(exe)), exit: result.status, signal: result.signal, passed: pass, failed: fail,
    childStatus: statusLine?.[1] ?? null, childDiagnosticExcerpt: excerpt,
    stdoutSha256: digest(result.stdout), stderrSha256: digest(result.stderr) });
  json(label + ".json", record);
  const outcome = { label, source: sha, feature, testThreads: count, selected: roster.length, exit: result.status, outer: pass ? "ok" : fail ? "FAILED" : "unknown", child: record.childStatus };
  summaries.push(outcome);
  json("results.json", summaries);
  console.log(outcome, excerpt || out.split("\n").filter(line => line.includes("panicked") || line.includes("the native process should")).join("\n"));
  if (before !== record.afterSha256 || pass === fail || result.signal) throw Error("Executable or observed test identity could not be verified");
  if (result.status !== 0) anyFailure = true;
  if (out.includes("job_member=false") || out.includes("unrelated_handle_inherited=true") || (fail && !statusLine)) throw Error("Process ownership or runner result requires assessment; stopping comparisons");
  return { fail, out, filters: native.filters, roster };
}

const isolated = ["--exact", test];
const a = run("01-candidate-isolated", candidate, "default", isolated);
const b = run("02-candidate-native", candidate, "default");
const c = run("03-baseline-matched", baseline, "default", a.fail ? isolated : b.filters);
if ((a.fail || b.fail) && !c.fail) {
  // Hold the source fixed and compare the original Windows native selection.
  const baseFilters = c.filters;
  const d = run("04-candidate-baseline-selection", candidate, "default", baseFilters);
  const revealing = a.fail ? isolated : b.filters;
  const e = run("05-candidate-real-execution", candidate, "real-execution", revealing);
  if (!a.fail && b.fail && !d.fail && !e.fail) {
    run("06-candidate-serial", candidate, "default", b.filters, 1);
  }
} else if (b.fail && !a.fail && c.fail) {
  // Compare just the normal process group when both parallel suites fail.
  run("04-baseline-process-group", baseline, "default", ["owned_process::"]);
}
console.log("Comparison complete", summaries);
if (anyFailure) process.exitCode = 1;
