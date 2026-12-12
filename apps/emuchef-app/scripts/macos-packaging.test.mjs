import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import {
  APPLE_VARIABLE_ALLOWLIST,
  appTreeDigest,
  assertSafeManifest,
  canonicalJson,
  catalogDigest,
  compareReleaseManifests,
  createReleaseManifest,
  developerIdBuildEnvironment,
  discoverArtifacts,
  forbiddenBinaryReason,
  forbiddenBundleReason,
  localBuildEnvironment,
  normalizedBuildEnvironment,
  normalizedContentManifest,
  parseOptions,
  qualificationPolicy,
  requireThinArm64,
  resetBundleOutputForBuild,
  runChecked,
  semanticDigest,
  validateDeveloperIdEnvironment,
  validatePackagingConfiguration,
  validateQualificationProbe,
} from "./macos-packaging.mjs";
import {
  buildNormalizedContent,
  classifySigningState,
  selectArtifacts,
  validateDeveloperIdMetadata,
  validateInfoPlist,
  validatePackagedPolicy,
} from "./macos-packaging-policy.mjs";

const goodConfig = {
  packageJson: { version: "0.1.0" },
  cargoToml: '[package]\nname = "emuchef-app"\nversion = "0.1.0"\n',
  targetTriple: "aarch64-apple-darwin",
  tauriConfig: {
    productName: "EmuChef",
    version: "0.1.0",
    identifier: "com.emuchef.desktop",
    build: {},
    app: { security: { csp: "default-src 'self'" } },
    bundle: {
      icon: ["icons/icon.icns"],
      externalBin: ["binaries/emuchef"],
      resources: {
        a: "catalog/apps",
        b: "catalog/device_plans",
        c: "catalog/device_profiles",
        d: "catalog/recipes",
        e: "qualification/qualification-policy.json",
      },
      macOS: { signingIdentity: "-", hardenedRuntime: true, minimumSystemVersion: "11.0" },
    },
  },
};

test("local mode ignores and neutralizes the fixed Apple variable allowlist", () => {
  const secret = "DO-NOT-PRINT-THIS";
  const populated = Object.fromEntries(APPLE_VARIABLE_ALLOWLIST.map((name) => [name, `${secret}-${name}`]));
  const withCredentials = localBuildEnvironment({ KEEP: "yes", ...populated });
  const withoutCredentials = localBuildEnvironment({ KEEP: "yes" });
  assert.equal(withCredentials.KEEP, "yes");
  assert.equal(withCredentials.APPLE_SIGNING_IDENTITY, "-");
  assert.deepEqual(withCredentials, withoutCredentials);
  assert.doesNotMatch(JSON.stringify(withCredentials), new RegExp(secret));
});

test("developer-id mode reads only the allowlisted credential sets and returns no values", () => {
  const api = {
    APPLE_SIGNING_IDENTITY: "Developer ID Application: Example",
    APPLE_API_ISSUER: "issuer-secret",
    APPLE_API_KEY: "key-secret",
    APPLE_API_KEY_PATH: "/private/key.p8",
    UNRELATED_SECRET: "untouched",
  };
  assert.deepEqual(validateDeveloperIdEnvironment(api), { authentication: "app-store-connect-api" });
  assert.deepEqual(developerIdBuildEnvironment(api).summary, { authentication: "app-store-connect-api" });
  assert.deepEqual(
    validateDeveloperIdEnvironment({
      ...api,
      APPLE_ID: "id",
      APPLE_PASSWORD: "password",
      APPLE_TEAM_ID: "team",
    }),
    { authentication: "app-store-connect-api" },
  );
  assert.deepEqual(
    validateDeveloperIdEnvironment({
      APPLE_SIGNING_IDENTITY: "Developer ID Application: Example",
      APPLE_ID: "id",
      APPLE_PASSWORD: "password",
      APPLE_TEAM_ID: "team",
    }),
    { authentication: "apple-id" },
  );
  assert.throws(() => validateDeveloperIdEnvironment({}), /APPLE_SIGNING_IDENTITY/);
  assert.throws(
    () => validateDeveloperIdEnvironment({ APPLE_SIGNING_IDENTITY: "Apple Development: Example" }),
    /Developer ID Application/,
  );
  assert.throws(
    () => validateDeveloperIdEnvironment({ APPLE_SIGNING_IDENTITY: "Developer ID Application: Example" }),
    /requires either/,
  );
  assert.throws(
    () =>
      validateDeveloperIdEnvironment({
        APPLE_SIGNING_IDENTITY: "Developer ID Application: Example",
        APPLE_API_ISSUER: "issuer",
        APPLE_API_KEY: "   ",
        APPLE_API_KEY_PATH: 7,
      }),
    /requires either/,
  );
  for (const errorFactory of [
    () => validateDeveloperIdEnvironment({}),
    () => validateDeveloperIdEnvironment({ APPLE_SIGNING_IDENTITY: "Developer ID Application: Example" }),
  ]) {
    try {
      errorFactory();
    } catch (error) {
      assert.doesNotMatch(error.message, /issuer-secret|key-secret|password/);
    }
  }
});

test("credentialed CLI failures do not echo allowlisted values", () => {
  const sentinel = "CREDENTIAL-VALUE-MUST-NOT-APPEAR";
  const result = spawnSync(
    process.execPath,
    [path.join(import.meta.dirname, "macos-package.mjs"), "build", "--mode", "developer-id"],
    {
      cwd: path.resolve(import.meta.dirname, ".."),
      env: {
        ...process.env,
        APPLE_SIGNING_IDENTITY: `Developer ID Application: ${sentinel}`,
        APPLE_API_ISSUER: sentinel,
      },
      encoding: "utf8",
    },
  );
  assert.notEqual(result.status, 0);
  assert.doesNotMatch(`${result.stdout}\n${result.stderr}`, new RegExp(sentinel));
  assert.match(result.stderr, /requires either/);
});

test("normalized build environment replaces caller-dependent flags", () => {
  const result = normalizedBuildEnvironment(
    { RUSTFLAGS: "secret-path", CARGO_BUILD_RUSTFLAGS: "other", TAURI_ENV_DEBUG: "true" },
    { repoRoot: "/repo", homeDir: "/home/example", mode: "local" },
  );
  assert.equal(result.APPLE_SIGNING_IDENTITY, "-");
  assert.equal(result.RUSTFLAGS, undefined);
  assert.equal(result.CARGO_BUILD_RUSTFLAGS, undefined);
  assert.equal(result.TAURI_ENV_DEBUG, undefined);
  assert.match(result.CARGO_ENCODED_RUSTFLAGS, /emuchef-source/);
  assert.doesNotMatch(result.CARGO_ENCODED_RUSTFLAGS, /secret-path/);
  const developer = normalizedBuildEnvironment(
    {
      APPLE_SIGNING_IDENTITY: "Developer ID Application: Example",
      APPLE_API_ISSUER: "issuer",
      APPLE_API_KEY: "key",
      APPLE_API_KEY_PATH: "key.p8",
    },
    { repoRoot: "/repo", homeDir: "/home/example", mode: "developer-id" },
  );
  assert.equal(developer.APPLE_API_KEY, "key");
});

test("parses bounded packaging options", () => {
  assert.deepEqual(parseOptions([]), { mode: "local", positional: [] });
  assert.deepEqual(parseOptions(["--mode", "developer-id", "one", "two"]), {
    mode: "developer-id",
    positional: ["one", "two"],
  });
  assert.equal(parseOptions(["--app", "Example.app"]).app, "Example.app");
  assert.throws(() => parseOptions(["--mode"]), /requires a value/);
  assert.throws(() => parseOptions(["--mode", "wrong"]), /local or developer-id/);
  assert.throws(() => parseOptions(["--unknown"]), /unknown option/);
});

test("validates the complete qualified packaging configuration", () => {
  assert.deepEqual(validatePackagingConfiguration(goodConfig), {
    appVersion: "0.1.0",
    architecture: "arm64",
    targetTriple: "aarch64-apple-darwin",
  });
  const cases = [
    [{ cargoToml: '[package]\nname = "emuchef-app"\n' }, /package version/],
    [{ packageJson: { version: "0.2.0" } }, /versions must match/],
    [{ tauriConfig: { ...goodConfig.tauriConfig, identifier: "wrong" } }, /product identity/],
    [{ tauriConfig: { ...goodConfig.tauriConfig, productName: "wrong" } }, /product identity/],
    [{ tauriConfig: { ...goodConfig.tauriConfig, build: { devUrl: "http://localhost" } } }, /devUrl/],
    [{ tauriConfig: { ...goodConfig.tauriConfig, app: { security: { csp: "unsafe-eval" } } } }, /CSP/],
    [{ tauriConfig: { ...goodConfig.tauriConfig, app: { security: { csp: "http://127.0.0.1:5174" } } } }, /CSP/],
    [{ tauriConfig: { ...goodConfig.tauriConfig, bundle: { ...goodConfig.tauriConfig.bundle, externalBin: [] } } }, /externalBin/],
    [{ tauriConfig: { ...goodConfig.tauriConfig, bundle: { ...goodConfig.tauriConfig.bundle, resources: { e: "qualification/qualification-policy.json" } } } }, /omit catalog/],
    [{ tauriConfig: { ...goodConfig.tauriConfig, bundle: { ...goodConfig.tauriConfig.bundle, resources: { a: "catalog/apps", b: "catalog/device_plans", c: "catalog/device_profiles", d: "catalog/recipes" } } } }, /qualification policy/],
    [{ tauriConfig: { ...goodConfig.tauriConfig, bundle: { ...goodConfig.tauriConfig.bundle, macOS: { signingIdentity: "Developer ID", hardenedRuntime: true, minimumSystemVersion: "11.0" } } } }, /ad-hoc default/],
    [{ tauriConfig: { ...goodConfig.tauriConfig, bundle: { ...goodConfig.tauriConfig.bundle, macOS: { signingIdentity: "-", hardenedRuntime: false, minimumSystemVersion: "11.0" } } } }, /ad-hoc default/],
    [{ tauriConfig: { ...goodConfig.tauriConfig, bundle: { ...goodConfig.tauriConfig.bundle, macOS: { signingIdentity: "-", hardenedRuntime: true, minimumSystemVersion: "12.0" } } } }, /ad-hoc default/],
    [{ tauriConfig: { ...goodConfig.tauriConfig, bundle: { ...goodConfig.tauriConfig.bundle, icon: [] } } }, /icon/],
    [{ targetTriple: "x86_64-apple-darwin" }, /qualifies only/],
  ];
  for (const [override, pattern] of cases) {
    assert.throws(() => validatePackagingConfiguration({ ...goodConfig, ...override }), pattern);
  }
});

test("qualification metadata is explicit and real execution remains disabled", () => {
  assert.deepEqual(
    qualificationPolicy({ appVersion: "1.2.3", architecture: "arm64", targetTriple: "aarch64-apple-darwin" }),
    {
      schemaVersion: 1,
      qualificationPolicyVersion: 1,
      appVersion: "1.2.3",
      targetTriple: "aarch64-apple-darwin",
      architecture: "arm64",
      buildMode: "release",
      realExecutionEnabled: false,
    },
  );
});

test("canonical semantic digests ignore object key order and detect content changes", () => {
  assert.equal(canonicalJson({ b: 2, a: 1 }), canonicalJson({ a: 1, b: 2 }));
  assert.equal(semanticDigest({ b: 2, a: 1 }), semanticDigest({ a: 1, b: 2 }));
  assert.notEqual(semanticDigest({ a: 1 }), semanticDigest({ a: 2 }));
});

function qualificationManifest(sourceCommit = "a".repeat(40)) {
  const identityScope = "this-produced-build-only";
  return createReleaseManifest({
    normalized: qualifiedContent(),
    rawArtifacts: {
      app: {
        name: "EmuChef.app",
        treeSha256: semanticDigest("app"),
        mainExecutableSha256: semanticDigest("signed main"),
        sidecarSha256: semanticDigest("signed sidecar"),
        identityScope,
      },
      dmg: { name: "EmuChef.dmg", sha256: semanticDigest("dmg"), identityScope },
    },
    provenance: {
      sourceCommit,
      trackedWorktreeDirty: false,
      targetTriple: goodConfig.targetTriple,
      buildMode: "release",
      toolchain: { node: "v22", npm: "10", rustc: "rustc 1", cargo: "cargo 1", tauri: "tauri 2" },
    },
    signingState: "ad-hoc",
  });
}

test("normalized comparison ignores raw artifact volatility but detects real content changes", () => {
  const left = qualificationManifest();
  const right = structuredClone(left);
  right.rawArtifactIdentities.app.treeSha256 = semanticDigest("another app");
  right.rawArtifactIdentities.dmg.sha256 = semanticDigest("another dmg");
  assert.deepEqual(compareReleaseManifests(left, right), {
    normalizedContentMatches: true,
    rawArtifactHashesMayDiffer: true,
    result: "equivalent-normalized-content",
  });
  right.normalizedContent = normalizedContentManifest({
    ...left.normalizedContent.content,
    catalog: { sha256: semanticDigest("changed"), fileCount: 1 },
  });
  const changed = compareReleaseManifests(left, right);
  assert.equal(changed.normalizedContentMatches, false);
  assert.equal(changed.result, "meaningful-content-difference");
  assert.equal(left.reproducibility.byteIdenticalSignedArtifactsClaimed, false);
  assert.equal(left.reproducibility.rawHashesArePerBuildIdentities, true);
});

test("matching invalid manifests and either invalid input fail repeatability qualification", () => {
  const valid = qualificationManifest();
  function reject(manifest, field) {
    for (const [left, right] of [[manifest, manifest], [valid, manifest], [manifest, valid]]) {
      const result = compareReleaseManifests(left, right);
      assert.equal(result.normalizedContentMatches, false, field);
      assert.equal(result.result, "invalid-qualification-manifest", field);
    }
  }
  for (const value of [null, undefined, {}, [], 1]) reject(value, "manifest");
  for (const [field, value] of [
    ["schemaVersion", "1"],
    ["qualificationPolicyVersion", 2],
    ["reproducibility", null],
    ["provenance", null],
    ["provenance.sourceCommit", "short"],
    ["provenance.sourceCommit", null],
    ["provenance.trackedWorktreeDirty", true],
    ["provenance.trackedWorktreeDirty", undefined],
    ["provenance.targetTriple", "x86_64-apple-darwin"],
    ["provenance.buildMode", "debug"],
    ["provenance.toolchain", null],
    ["provenance.toolchain.node", ""],
    ["provenance.toolchain.tauri", "/Users/builder/tauri"],
    ["verification", null],
    ["verification.signing", "developer-id"],
    ["verification.bundleContents", "failed"],
    ["verification.cleanEnvironmentSmoke", undefined],
    ["rawArtifactIdentities", null],
    ["rawArtifactIdentities.app.treeSha256", "invalid"],
    ["rawArtifactIdentities.dmg", null],
    ["normalizedContent", null],
    ["normalizedContent.normalizedContentSha256", undefined],
    ["normalizedContent.normalizedContentSha256", semanticDigest("unrelated")],
    ["normalizedContent.content", null],
    ["normalizedContent.content", {}],
    ["normalizedContent.content.qualificationPolicyVersion", 2],
    ["normalizedContent.content.product", {}],
    ["normalizedContent.content.target.targetTriple", "x86_64-apple-darwin"],
    ["normalizedContent.content.target.architecture", "x86_64"],
    ["normalizedContent.content.target.buildMode", "debug"],
    ["normalizedContent.content.qualificationPolicy.schemaVersion", 2],
    ["normalizedContent.content.qualificationPolicy.realExecutionEnabled", true],
    ["normalizedContent.content.qualificationPolicy.targetTriple", "x86_64-apple-darwin"],
    ["normalizedContent.content.catalog.fileCount", 0],
    ["normalizedContent.content.catalog.sha256", "not a digest"],
    ["normalizedContent.content.executables.main.unsignedContentSha256", "invalid"],
    ["normalizedContent.content.executables.main", {}],
    ["normalizedContent.content.executables.sidecar.relativePath", ""],
    ["normalizedContent.content.infoPlist", null],
    ["normalizedContent.content.infoPlist.CFBundleVersion", "9.9.9"],
    ["normalizedContent.content.capabilities.value", {}],
    ["normalizedContent.content.capabilities.value", null],
    ["normalizedContent.content.capabilities.value.description", null],
    ["normalizedContent.content.capabilities.value.windows", [null]],
    ["normalizedContent.content.capabilities.value.windows", ["*"]],
    ["normalizedContent.content.capabilities.value.permissions", ["core:default", "core:default"]],
    ["normalizedContent.content.capabilities.value.permissions", [null]],
    ["normalizedContent.content.capabilities.value.permissions", [" "]],
    ["normalizedContent.content.capabilities.semanticSha256", semanticDigest("other")],
    ["normalizedContent.content.tauriSecurity", null],
    ["normalizedContent.content.tauriSecurity.resources", null],
    ["normalizedContent.content.tauriSecurity.resources", Object.values(goodConfig.tauriConfig.bundle.resources)],
    ["normalizedContent.content.tauriSecurity.resources", { ...goodConfig.tauriConfig.bundle.resources, extra: null }],
    ["normalizedContent.content.tauriSecurity.macOS.hardenedRuntime", false],
  ]) {
    const invalid = structuredClone(valid);
    const keys = field.split(".");
    const key = keys.pop();
    const parent = keys.reduce((object, part) => object[part], invalid);
    if (value === undefined) delete parent[key];
    else parent[key] = value;
    if (field.startsWith("normalizedContent.content.capabilities.value.")) {
      const { capabilities } = invalid.normalizedContent.content;
      capabilities.semanticSha256 = semanticDigest(capabilities.value);
    }
    // A recomputed digest must not make incomplete content eligible.
    if (field.startsWith("normalizedContent.content")) {
      invalid.normalizedContent.normalizedContentSha256 = semanticDigest(invalid.normalizedContent.content);
    }
    reject(invalid, field);
  }
  const other = qualificationManifest("b".repeat(40));
  assert.equal(compareReleaseManifests(valid, other).normalizedContentMatches, false);
});

test("compare emits one JSON result bound to the script checkout, even from another directory", (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "emuchef-manifest-test-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const head = runChecked("git", ["rev-parse", "HEAD"], { cwd: import.meta.dirname }).stdout.trim();
  const first = path.join(root, "first.json");
  const second = path.join(root, "second.json");
  function compare(expectedStatus, expectedResult) {
    const result = spawnSync(
      process.execPath,
      [path.join(import.meta.dirname, "macos-package.mjs"), "compare", first, second],
      { cwd: root, encoding: "utf8" },
    );
    assert.equal(result.status, expectedStatus, result.stderr);
    assert.equal(result.stderr, "");
    assert.deepEqual(JSON.parse(result.stdout), {
      kind: "macos_normalized_repeatability",
      status: expectedStatus === 0 ? "passed" : "failed",
      normalizedContentMatches: expectedStatus === 0,
      rawArtifactHashesMayDiffer: true,
      result: expectedResult,
    });
  }
  const current = qualificationManifest(head);
  fs.writeFileSync(first, JSON.stringify(current));
  compare(1, "invalid-qualification-manifest");
  fs.writeFileSync(second, JSON.stringify(current));
  compare(0, "equivalent-normalized-content");
  current.normalizedContent.content.catalog.fileCount++;
  fs.writeFileSync(second, JSON.stringify(current));
  compare(1, "invalid-qualification-manifest");
  current.normalizedContent = normalizedContentManifest(current.normalizedContent.content);
  fs.writeFileSync(second, JSON.stringify(current));
  compare(1, "meaningful-content-difference");
  const stale = qualificationManifest(head === "a".repeat(40) ? "b".repeat(40) : "a".repeat(40));
  for (const file of [first, second]) fs.writeFileSync(file, JSON.stringify(stale));
  compare(1, "invalid-qualification-manifest");
  fs.writeFileSync(first, "invalid JSON");
  compare(1, "invalid-qualification-manifest");
});

test("manifest sanitizer rejects credentials and caller paths", () => {
  assert.equal(assertSafeManifest({ safe: true }), true);
  assert.throws(() => assertSafeManifest({ path: "/Users/example/build" }), /forbidden/);
  assert.throws(() => assertSafeManifest({ APPLE_PASSWORD: "value" }), /forbidden/);
  assert.throws(() => assertSafeManifest({ deviceSerial: "value" }), /forbidden/);
  assert.equal(assertSafeManifest({ safe: true }, { forbiddenValues: [""] }), true);
  assert.throws(() => assertSafeManifest({ safe: "hidden-value" }, { forbiddenValues: ["hidden-value"] }), /credential value/);
});

test("binary path-leak detection ignores its own guard tokens but rejects concrete paths", () => {
  assert.equal(forbiddenBinaryReason("/Users//home/"), false);
  assert.equal(forbiddenBinaryReason("/System/Library/Frameworks/WebKit.framework/WebKit"), false);
  assert.equal(forbiddenBinaryReason("/Users/developer/Projects/other/lib.dylib"), true);
  assert.equal(forbiddenBinaryReason("/home/builder/work/lib.so"), true);
  assert.equal(forbiddenBinaryReason("http://localhost:5174"), true);
});

test("bundle safety checks reject development content and non-qualified architectures", () => {
  assert.equal(forbiddenBundleReason("Contents/Resources/assets/index.js"), false);
  assert.equal(forbiddenBundleReason("Contents/Resources/node_modules/module.js"), true);
  assert.equal(forbiddenBundleReason("Contents/Resources/assets/index.js.map"), true);
  assert.doesNotThrow(() => requireThinArm64("sidecar", "Mach-O 64-bit executable arm64"));
  assert.throws(() => requireThinArm64("sidecar", "Mach-O 64-bit executable x86_64"), /thin arm64/);
  assert.throws(
    () => requireThinArm64("sidecar", "Mach-O universal binary with 2 architectures: arm64 x86_64"),
    /thin arm64/,
  );
});

test("qualification probe requires all safe runtime facts", () => {
  const report = {
    kind: "macos_packaged_app_qualification",
    status: "passed",
    runtimeReady: true,
    catalogLoaded: true,
    readOnlyCatalogOperation: true,
    realExecutionEnabled: false,
  };
  assert.equal(validateQualificationProbe(report), report);
  for (const [field, value] of [
    ["kind", "wrong"],
    ["status", "failed"],
    ["runtimeReady", false],
    ["catalogLoaded", false],
    ["readOnlyCatalogOperation", false],
    ["realExecutionEnabled", true],
  ]) {
    assert.throws(() => validateQualificationProbe({ ...report, [field]: value }), /did not prove/);
  }
});

test("pure bundle metadata policy validates every security-relevant field", () => {
  const info = {
    CFBundleIdentifier: "com.emuchef.desktop",
    CFBundleDisplayName: "EmuChef",
    CFBundleShortVersionString: "0.1.0",
    CFBundleVersion: "0.1.0",
    LSMinimumSystemVersion: "11.0",
    CFBundlePackageType: "APPL",
    CFBundleExecutable: "emuchef-app",
  };
  assert.equal(validateInfoPlist(info, goodConfig.tauriConfig), info);
  for (const field of [
    "CFBundleIdentifier",
    "CFBundleDisplayName",
    "CFBundleShortVersionString",
    "CFBundleVersion",
    "LSMinimumSystemVersion",
    "CFBundlePackageType",
  ]) {
    assert.throws(() => validateInfoPlist({ ...info, [field]: "wrong" }, goodConfig.tauriConfig), new RegExp(field));
  }

  const policy = qualificationPolicy({
    appVersion: "0.1.0",
    architecture: "arm64",
    targetTriple: "aarch64-apple-darwin",
  });
  assert.equal(validatePackagedPolicy(policy, "0.1.0"), policy);
  for (const [field, value] of [
    ["qualificationPolicyVersion", 2],
    ["realExecutionEnabled", true],
    ["targetTriple", "x86_64-apple-darwin"],
    ["appVersion", "9.9.9"],
  ]) {
    assert.throws(() => validatePackagedPolicy({ ...policy, [field]: value }, "0.1.0"), /inconsistent/);
  }
});

test("pure signing and artifact policies fail closed", () => {
  assert.equal(classifySigningState(0, "Signature=adhoc"), "ad-hoc");
  assert.equal(
    classifySigningState(0, "Authority=Developer ID Application: Example"),
    "developer-id",
  );
  assert.throws(() => classifySigningState(1, "Signature=adhoc"), /neither valid/);
  assert.throws(() => classifySigningState(0, "unsigned"), /neither valid/);
  assert.deepEqual(selectArtifacts(["EmuChef.app"], ["EmuChef.dmg"]), {
    appPath: "EmuChef.app",
    dmgPath: "EmuChef.dmg",
  });
  assert.throws(() => selectArtifacts([], ["EmuChef.dmg"]), /exactly one/);
  assert.throws(() => selectArtifacts(["EmuChef.app"], []), /exactly one/);

  const metadata = "Authority=Developer ID Application: Example\nTimestamp=2026-07-14\nflags=0x10000(runtime)";
  assert.equal(validateDeveloperIdMetadata(metadata), true);
  for (const invalid of [
    "Timestamp=2026-07-14\nflags=runtime",
    "Authority=Developer ID Application: Example\nflags=runtime",
    "Authority=Developer ID Application: Example\nTimestamp=none\nflags=runtime",
    "Authority=Developer ID Application: Example\nTimestamp=2026-07-14",
  ]) {
    assert.throws(() => validateDeveloperIdMetadata(invalid), /required Developer ID metadata/);
  }
});

function qualifiedContent() {
  const verification = {
    info: {
      CFBundleDisplayName: "EmuChef",
      CFBundleExecutable: "emuchef-app",
      CFBundleIdentifier: "com.emuchef.desktop",
      CFBundlePackageType: "APPL",
      CFBundleShortVersionString: "0.1.0",
      CFBundleVersion: "0.1.0",
      LSMinimumSystemVersion: "11.0",
    },
    policy: qualificationPolicy({
      appVersion: "0.1.0",
      architecture: "arm64",
      targetTriple: "aarch64-apple-darwin",
    }),
    catalog: { fileCount: 18, sha256: semanticDigest("catalog") },
  };
  return buildNormalizedContent(
    verification,
    JSON.parse(fs.readFileSync(new URL("../src-tauri/capabilities/default.json", import.meta.url), "utf8")),
    goodConfig.tauriConfig,
    { main: semanticDigest("main"), sidecar: semanticDigest("sidecar") },
  );
}

test("normalized content assembly covers executable, resource, and security semantics", () => {
  const normalized = qualifiedContent();
  assert.equal(normalized.content.executables.main.unsignedContentSha256, semanticDigest("main"));
  assert.equal(normalized.content.executables.sidecar.unsignedContentSha256, semanticDigest("sidecar"));
  assert.equal(normalized.content.qualificationPolicy.realExecutionEnabled, false);
  assert.equal(normalized.content.capabilities.value.permissions[0], "core:default");
  assert.match(normalized.normalizedContentSha256, /^[a-f0-9]{64}$/);
});

test("tree and catalog digests ignore mtimes but detect content changes", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "emuchef-digest-test-"));
  try {
    fs.mkdirSync(path.join(root, "app"));
    fs.writeFileSync(path.join(root, "app", "one"), "one");
    const first = appTreeDigest(path.join(root, "app"));
    fs.utimesSync(path.join(root, "app", "one"), new Date(0), new Date());
    assert.equal(appTreeDigest(path.join(root, "app")), first);
    fs.writeFileSync(path.join(root, "app", "one"), "two");
    assert.notEqual(appTreeDigest(path.join(root, "app")), first);

    const catalog = path.join(root, "catalog");
    for (const directory of ["apps", "device_plans", "device_profiles", "recipes"]) {
      fs.mkdirSync(path.join(catalog, directory), { recursive: true });
      fs.writeFileSync(path.join(catalog, directory, "one.yaml"), directory);
    }
    const catalogFirst = catalogDigest(catalog);
    assert.equal(catalogFirst.fileCount, 4);
    fs.utimesSync(path.join(catalog, "apps", "one.yaml"), new Date(), new Date());
    assert.deepEqual(catalogDigest(catalog), catalogFirst);
    fs.writeFileSync(path.join(catalog, "apps", "one.yaml"), "changed");
    assert.notEqual(catalogDigest(catalog).sha256, catalogFirst.sha256);
    fs.symlinkSync("one.yaml", path.join(catalog, "apps", "linked.yaml"));
    assert.throws(() => catalogDigest(catalog), /symlink/);
    fs.unlinkSync(path.join(catalog, "apps", "linked.yaml"));
    fs.writeFileSync(path.join(catalog, "apps", "unexpected.txt"), "unsupported");
    assert.throws(() => catalogDigest(catalog), /unsupported content/);
    fs.unlinkSync(path.join(catalog, "apps", "unexpected.txt"));
    fs.rmSync(path.join(catalog, "recipes"), { recursive: true });
    assert.throws(() => catalogDigest(catalog), /catalog\/recipes is missing/);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

function createCatalogDirectories(catalog) {
  for (const directory of ["apps", "device_plans", "device_profiles", "recipes"]) {
    fs.mkdirSync(path.join(catalog, directory), { recursive: true });
  }
}

test("catalog digest hashes safe app configuration templates by relative path and bytes", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "emuchef-catalog-template-test-"));
  try {
    const catalog = path.join(root, "catalog");
    createCatalogDirectories(catalog);
    const templateDirectory = path.join(catalog, "apps", "retroarch");
    fs.mkdirSync(templateDirectory);
    const template = path.join(templateDirectory, "default.cfg");
    fs.writeFileSync(template, "video_threaded=false\n");

    const first = catalogDigest(catalog);
    assert.deepEqual(first, {
      fileCount: 1,
      sha256: "0ab78f37bebda1fad655301fa95d6c4d259204c4b7323cc5db1f3e0fe1d6f035",
    });

    fs.utimesSync(template, new Date(0), new Date(0));
    assert.deepEqual(catalogDigest(catalog), first);

    const linkedTemplate = path.join(templateDirectory, "linked.cfg");
    fs.symlinkSync("default.cfg", linkedTemplate);
    assert.throws(() => catalogDigest(catalog), /symlink/);
    fs.unlinkSync(linkedTemplate);

    fs.writeFileSync(template, "video_threaded=true\n");
    const changedBytes = catalogDigest(catalog);
    assert.notEqual(changedBytes.sha256, first.sha256);

    fs.renameSync(template, path.join(templateDirectory, "alternate.cfg"));
    assert.notEqual(catalogDigest(catalog).sha256, changedBytes.sha256);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("catalog digest rejects templates outside safe apps app-id paths and unsupported extensions", () => {
  for (const relative of [
    "apps/default.cfg",
    "apps/Retroarch/default.cfg",
    "apps/retroarch/bad name.cfg",
    "apps/retroarch/default.txt",
    "recipes/retroarch/default.cfg",
    "device_profiles/retroarch/default.cfg",
  ]) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "emuchef-catalog-invalid-template-test-"));
    try {
      const catalog = path.join(root, "catalog");
      createCatalogDirectories(catalog);
      const file = path.join(catalog, relative);
      fs.mkdirSync(path.dirname(file), { recursive: true });
      fs.writeFileSync(file, "video_threaded=false\n");
      assert.throws(() => catalogDigest(catalog), /unsupported content/, relative);
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  }
});

test("catalog digest rejects a symlinked required catalog directory", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "emuchef-catalog-symlink-test-"));
  try {
    const catalog = path.join(root, "catalog");
    createCatalogDirectories(catalog);
    fs.renameSync(path.join(catalog, "apps"), path.join(catalog, "apps-target"));
    fs.symlinkSync("apps-target", path.join(catalog, "apps"));
    assert.throws(() => catalogDigest(catalog), /catalog\/apps is missing/);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("artifact discovery rejects missing or ambiguous outputs", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "emuchef-artifact-test-"));
  try {
    fs.mkdirSync(path.join(root, "macos"));
    fs.mkdirSync(path.join(root, "dmg"));
    assert.throws(() => discoverArtifacts(root), /exactly one/);
    fs.mkdirSync(path.join(root, "macos", "EmuChef.app"));
    fs.writeFileSync(path.join(root, "dmg", "EmuChef.dmg"), "dmg");
    assert.deepEqual(discoverArtifacts(root), {
      appPath: path.join(root, "macos", "EmuChef.app"),
      dmgPath: path.join(root, "dmg", "EmuChef.dmg"),
    });
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("bundle reset preserves existing output when the release guard rejects", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "emuchef-bundle-reset-guard-test-"));
  const bundleRoot = path.join(
    root,
    "apps",
    "emuchef-app",
    "src-tauri",
    "target",
    "release",
    "bundle",
  );

  try {
    fs.mkdirSync(bundleRoot, { recursive: true });
    const sentinel = path.join(bundleRoot, "previous-release.txt");
    fs.writeFileSync(sentinel, "preserve pinned release output");

    assert.throws(
      () => resetBundleOutputForBuild({
        paths: { repoRoot: root, bundleRoot },
        assertBuildAllowed: () => {
          throw new Error("qualification state is pinned");
        },
      }),
      /qualification state is pinned/,
    );
    assert.equal(fs.readFileSync(sentinel, "utf8"), "preserve pinned release output");
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("bundle reset rejects a symlinked target parent without deleting outside output", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "emuchef-bundle-reset-symlink-test-"));
  const externalRoot = fs.mkdtempSync(path.join(os.tmpdir(), "emuchef-bundle-external-"));
  const relativeTarget = path.join("apps", "emuchef-app", "src-tauri", "target");
  const targetParent = path.join(root, relativeTarget);
  const externalBundle = path.join(externalRoot, "release", "bundle");
  const bundleRoot = path.join(targetParent, "release", "bundle");

  try {
    fs.mkdirSync(path.dirname(targetParent), { recursive: true });
    fs.mkdirSync(externalBundle, { recursive: true });
    const sentinel = path.join(externalBundle, "outside-release.txt");
    fs.writeFileSync(sentinel, "preserve outside output");
    fs.symlinkSync(externalRoot, targetParent, "dir");

    assert.throws(
      () => resetBundleOutputForBuild({ paths: { repoRoot: root, bundleRoot } }),
      /symlink or non-directory component/,
    );
    assert.equal(fs.readFileSync(sentinel, "utf8"), "preserve outside output");
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
    fs.rmSync(externalRoot, { recursive: true, force: true });
  }
});
