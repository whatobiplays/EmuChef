/**
 * Source-level regression checks for security boundaries that are not fully
 * observable through the application logic tests.
 *
 * These checks deliberately verify ownership and enablement constraints at the
 * IPC boundary. They complement, rather than replace, Rust behavioral tests.
 */
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const appDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const APP_ROOT = appDir;
const rustSourceDir = path.join(appDir, "src-tauri/src");

function read(relativePath) {
  return fs.readFileSync(path.join(appDir, relativePath), "utf8");
}

function commandTokens(command) {
  return command.trim().split(/\s+/);
}

function commandFeatures(command) {
  const tokens = commandTokens(command);
  const features = new Set();
  for (let index = 0; index < tokens.length; index += 1) {
    const token = tokens[index];
    if (token.startsWith("--features=")) {
      for (const feature of token.slice("--features=".length).split(",")) {
        if (feature) features.add(feature);
      }
    } else if (token === "--features" || token === "-f") {
      for (const feature of (tokens[index + 1] ?? "").split(",")) {
        if (feature) features.add(feature);
      }
    }
  }
  return features;
}

function sourceSlice(source, startMarker, endMarker) {
  const start = source.indexOf(startMarker);
  const end = source.indexOf(endMarker, start + startMarker.length);
  assert.notEqual(start, -1, `missing source marker: ${startMarker}`);
  assert.notEqual(end, -1, `missing source marker: ${endMarker}`);
  return source.slice(start, end);
}

test("React qualification API exposes only opaque authority", () => {
  const apiSource = fs.readFileSync(path.join(APP_ROOT, "src/api.ts"), "utf8");
  for (const forbidden of [
    "candidatePath",
    "repositoryPath",
    "evidencePath",
    "toolPath",
    "executablePath",
  ]) {
    assert.equal(apiSource.includes(forbidden), false, forbidden);
  }
});

test("production CSP has no web network origin", () => {
  const config = JSON.parse(fs.readFileSync(path.join(appDir, "src-tauri/tauri.conf.json"), "utf8"));
  const csp = config.app.security.csp;
  assert.equal(csp.includes("https:"), false);
  assert.equal(csp.includes("unsafe-eval"), false);
  assert.deepEqual(config.bundle.externalBin, ["binaries/emuchef"]);
});

test("app does not bundle or fetch Platform-Tools", () => {
  const config = read("src-tauri/tauri.conf.json");
  assert.equal(/platform-tools|latest-darwin\.zip/i.test(config), false);
  const packageJson = read("package.json");
  assert.equal(/axios|node-fetch|updater/i.test(packageJson), false);
  const rustSources = fs
    .readdirSync(rustSourceDir)
    .filter((name) => name.endsWith(".rs") && name !== "updates.rs")
    .map((name) => read(`src-tauri/src/${name}`))
    .join("\n");
  assert.equal(/reqwest|hyper::client|ureq|download_to|latest-darwin\.zip/i.test(rustSources), false);
});

test("manual update discovery keeps all navigation and trust authority in Rust", () => {
  const api = read("src/api.ts");
  const types = read("src/types.ts");
  const updates = read("src-tauri/src/updates.rs");
  const app = read("src-tauri/src/lib.rs");
  const capability = JSON.parse(read("src-tauri/capabilities/default.json"));
  const cargo = read("src-tauri/Cargo.toml");
  const frontend = `${read("src/App.tsx")}\n${read("src/UpdatesPanel.tsx")}`;
  const updateApi = sourceSlice(api, "getUpdateStatus:", "\n};");

  assert.doesNotMatch(`${cargo}\n${app}`, /tauri-plugin-updater|tauri_plugin_updater/i);
  assert.deepEqual(capability.permissions, ["core:default"]);
  assert.doesNotMatch(frontend, /@tauri-apps\/plugin-opener|openUrl|openPath|https?:\/\//i);
  assert.doesNotMatch(updateApi, /\b(?:url|uri|path|signature|publicKey|privateKey|endpoint|origin)\b/i);
  assert.doesNotMatch(types, /interface UpdateStatus[\s\S]{0,900}\b(?:url|uri|path|signature|key|endpoint|origin)\??:/i);
  assert.match(updates, /app\.opener\(\)\s*\.open_url\(candidate\.manifest\.dmg_url/s);
  assert.match(updates, /redirect\(reqwest::redirect::Policy::none\(\)\)/);
  assert.match(updates, /\.no_proxy\(\)/);
  assert.match(updates, /\.header\(ACCEPT_ENCODING, "identity"\)/);
});

test("production update trust is fail-closed and fixture authority is separate", () => {
  assert.deepEqual(JSON.parse(read("src-tauri/update-trust.json")), {
    schemaVersion: 1,
    configured: false,
  });
  const fixture = JSON.parse(read("tests/fixtures/update-trust.json"));
  assert.equal(fixture.configured, true);
  assert.match(fixture.metadataKeyId, /^test-/);
  assert.notEqual(read("src-tauri/update-trust.json").includes(fixture.metadataPublicKey), true);
});

test("Updates UI is accessible, manual, and explicit about browser download trust", () => {
  const panel = read("src/UpdatesPanel.tsx");
  assert.match(panel, /<AccessibleDialog/);
  assert.match(panel, /initialFocusRef=\{closeRef\}/);
  assert.match(panel, /dismissible=\{!closeBlocked\}/);
  assert.match(panel, /onDismissBlocked=/);
  assert.match(panel, /Install the update manually/);
  assert.match(panel, /EmuChef verifies the release information/);
  assert.match(panel, /Your browser[\s\S]*downloads the installer,[\s\S]*macOS checks the app/);
  assert.doesNotMatch(panel, /status\?\.dmgSha256|Release SHA-256|Developer ID|notarization|stapling|Gatekeeper/);
  assert.match(panel, /role=\{status\.state === "failed" \? "alert" : "status"\}/);
});

test("update manifest release preparation reuses Phase 3E credentialed verification", () => {
  const packaging = read("scripts/macos-packaging.mjs");
  const release = read("scripts/macos-update-manifest.mjs");
  const packageJson = JSON.parse(read("package.json"));
  assert.match(packaging, /verifyCredentialedRelease\(app\.appPath, dmgPath/);
  assert.match(packaging, /hdiutil", \["attach", "-readonly", "-nobrowse"/);
  assert.match(packaging, /appTreeDigest\(contained\.appPath[\s\S]*appTreeDigest\(app\.appPath/);
  assert.match(release, /verifyCredentialedUpdateArtifacts\(appPath, dmgPath\)/);
  assert.doesNotMatch(release, /private[-_ ]?key|sign\(/i);
  assert.equal(packageJson.scripts["release:macos:update-manifest"], "node scripts/macos-update-manifest.mjs");
});

test("Platform-Tools setup exposes only the official page and no React path argument", () => {
  const adb = read("src-tauri/src/adb.rs");
  const commands = read("src-tauri/src/commands.rs");
  const api = read("src/api.ts");
  assert.match(
    adb,
    /PLATFORM_TOOLS_URL: &str = "https:\/\/developer\.android\.com\/tools\/releases\/platform-tools"/,
  );
  assert.match(
    commands,
    /pub async fn pick_platform_tools_zip\(app: AppHandle\)/,
  );
  assert.match(
    commands,
    /pub async fn install_platform_tools_selection\(\s*selection_handle: String,\s*expected_revision: Option<u64>,\s*app: AppHandle/s,
  );
  assert.doesNotMatch(api, /pickPlatformToolsZip:\s*\([^)]*(path|file)/i);
  assert.doesNotMatch(api, /installPlatformToolsSelection:\s*\([^)]*(path|file)/i);
  assert.doesNotMatch(commands, /open_platform_tools_download_page\([^)]*(url|uri):/i);
});

test("Platform-Tools picker and installation split filesystem authority across an opaque handle", () => {
  const commands = read("src-tauri/src/commands.rs");
  const pickerStart = commands.indexOf("pub async fn pick_platform_tools_zip");
  const installStart = commands.indexOf("pub async fn install_platform_tools_selection");
  const installEnd = commands.indexOf("pub(crate) type PickerCompletion", installStart);
  const pickerCommand = commands.slice(pickerStart, installStart);
  const installCommand = commands.slice(installStart, installEnd);
  assert.notEqual(pickerStart, -1);
  assert.notEqual(installStart, -1);
  assert.match(pickerCommand, /picker\.pick_file\(/);
  assert.doesNotMatch(pickerCommand, /blocking_pick_file|run_import_task/);
  assert.match(pickerCommand, /\.replace\(path\)/);
  assert.match(installCommand, /\.take\(&selection_handle\)/);
  assert.match(installCommand, /run_import_task\(move \|\|/);
  assert.ok(installCommand.indexOf("run_import_task") < installCommand.indexOf(".await?"));
  assert.ok(installCommand.indexOf("drop(adb)") < installCommand.indexOf(".handles"));
  assert.doesNotMatch(installCommand, /picker\.pick_file|blocking_pick_file/);
  assert.match(commands, /tauri::async_runtime::spawn_blocking\(task\)/);
});

test("recipe input path dialogs keep picking and immediate validation in Tauri", () => {
  const commands = read("src-tauri/src/commands.rs");
  const api = read("src/api.ts");
  const start = commands.indexOf("pub async fn pick_input_path");
  const end = commands.indexOf("\npub(crate) fn catalog", start);
  const pickerCommand = commands.slice(start, end);
  assert.notEqual(start, -1);
  assert.notEqual(end, -1);
  assert.match(pickerCommand, /await_picker_selection\(/);
  assert.match(pickerCommand, /picker\.pick_file\(/);
  assert.match(pickerCommand, /picker\.pick_files\(/);
  assert.match(pickerCommand, /picker\.pick_folder\(/);
  assert.doesNotMatch(pickerCommand, /blocking_pick_/);
  assert.match(pickerCommand, /input_contracts[\s\S]*\.require\(request_generation, &input_key\)/);
  assert.match(pickerCommand, /std::fs::File::open|std::fs::read_dir/);
  const frontendPicker = sourceSlice(api, "pickInputPath:", "\n  listRecentConfigurations:");
  assert.doesNotMatch(frontendPicker, /pathKind|allowedExtensions|multiple/);
});

test("release ADB resolution cannot depend on PATH", () => {
  const adb = read("src-tauri/src/adb.rs");
  assert.match(
    adb,
    /#\[cfg\(debug_assertions\)\]\s*if let Some\(path\) = std::env::var_os\("EMUCHEF_ADB_PATH"\)/s,
  );
  assert.match(
    adb,
    /#\[cfg\(debug_assertions\)\]\s*if std::env::var\("EMUCHEF_ALLOW_SYSTEM_ADB"\)/s,
  );
  assert.match(adb, /\.env_clear\(\)/);
  assert.match(adb, /\.stdin\(Stdio::null\(\)\)/);
  assert.match(adb, /const PROCESS_TIMEOUT: Duration\s*=\s*Duration::from_secs\(\d+\);/);
  assert.match(adb, /const PROCESS_CLEANUP_TIMEOUT: Duration\s*=\s*Duration::from_secs\(\d+\);/);
  assert.match(adb, /Timer::after\(timeout\)/);
  assert.match(adb, /Timer::after\(PROCESS_CLEANUP_TIMEOUT\)/);
  assert.match(adb, /future::race\(/);
  assert.match(adb, /Command::new\(program\)/);
  assert.match(adb, /cleanup_process\(&mut child\)/);
  assert.match(adb, /child\.kill\(\)/);
  assert.doesNotMatch(adb, /Command::new\(\s*"adb"\s*\)/);
  assert.doesNotMatch(adb, /\b(?:which|where)\b/);
  assert.doesNotMatch(
    adb,
    /Command::new\(\s*"(?:sh|bash|zsh)"\s*\)|\b(?:sh|bash|zsh)\b\s+-c/,
  );
  assert.match(adb, /#\[cfg\(debug_assertions\)\]\s*fn find_system_adb\(\)/s);
  const debugPathLookup = sourceSlice(adb, "fn find_system_adb()", "\nfn setup_error");
  assert.match(debugPathLookup, /std::env::var_os\("PATH"\)/);
  const releaseSource = adb.replace(debugPathLookup, "");
  assert.doesNotMatch(
    releaseSource,
    /std::env::(?:var_os|var)\("PATH"\)|std::env::split_paths/,
  );
});

test("React DTOs contain opaque handles and no exact serial property", () => {
  const types = read("src/types.ts");
  const api = read("src/api.ts");
  const commands = read("src-tauri/src/commands.rs");
  assert.match(types, /deviceHandle: string/);
  assert.match(types, /reviewHandle: string/);
  assert.doesNotMatch(types, /(?:^|\s)serial\??:\s*string/m);
  assert.doesNotMatch(api, /(?:^|\W)serial(?:\W|$)/);
  assert.match(commands, /Sidecar DTOs are never returned directly/);
});

test("support and cache IPC expose opaque logical entries without filesystem authority", () => {
  const api = read("src/api.ts");
  const types = read("src/types.ts");
  const support = read("src-tauri/src/support.rs");
  const frontendApi = sourceSlice(api, "cacheInventory:", "\n};");
  assert.match(types, /cacheEntryHandle: string/);
  assert.doesNotMatch(frontendApi, /\b(?:cacheRoot|path|fileName|metadataPath|destination|rawBundle|url)\b/i);
  assert.match(support, /pub struct SupportStore/);
  assert.match(support, /fn canonical_cache_root/);
  assert.match(support, /fn delete_logical_entry/);
const filesystemSafeProjections = [
  "ValidationDiagnostic",
  "CacheEntry",
  "CacheInventory",
  "SupportSubsystemStatus",
  "SupportSnapshot",
  "OperationFenceTarget",
  "OperationFenceBackup",
  "OperationFenceRecord",
  "OperationFenceRecoveryInspection",
  "OriginalFilePreconditionProjection",
  "ConfigurationBackupWaiverReview",
].map((name) => sourceSlice(types, `export interface ${name}`, "\n}"));
assert.doesNotMatch(
  filesystemSafeProjections.join("\n"),
  /\b(?:path|targetPath|metadataPath|destination|fileName|rawBundle|url)\??:/i,
);
});

test("end-user cache root is injected only from trusted app-data startup", () => {
  const app = read("src-tauri/src/lib.rs");
  const sidecar = read("src-tauri/src/sidecar.rs");
  const backend = read("../../crates/emuchef-rust-backend/src/execution_session.rs");
  assert.match(app, /let cache_root = app_data\.join\("artifact-cache"\)/);
  assert.match(app, /SidecarState::new\(cache_root\.clone\(\)\)/);
  assert.match(sidecar, /\.arg\("--cache-root"\)\s*\.arg\(cache_root\)/s);
  assert.match(backend, /cache_root: root\.join\("\.emuchef_cache"\)\.join\("artifacts"\)/);
  assert.doesNotMatch(`${app}\n${sidecar}`, /EMUCHEF_(?:CACHE|ARTIFACT)|std::env::var[^\n]*CACHE/i);
});

test("saved configuration file authority remains behind opaque Tauri handles", () => {
  const api = read("src/api.ts");
  const types = read("src/types.ts");
  const saved = read("src-tauri/src/saved_configurations.rs");
  const frontendSavedApi = sourceSlice(
    api,
    "listRecentConfigurations:",
    "\n};",
  );
  assert.doesNotMatch(frontendSavedApi, /\b(?:path|documentId|configurationId|yaml|planDigest|reviewHandle|executionHandle|serial)\b/);
  assert.match(types, /configurationHandle: string/);
  assert.match(types, /devicePlan: string/);
  assert.doesNotMatch(types, /interface SavedConfigurationDocument[\s\S]{0,700}\b(?:path|documentId|configurationId|yaml|planDigest|reviewHandle|executionHandle|serial)\b/);
  assert.match(saved, /Configuration file[\s\S]*paths[\s\S]*remain in this module/);
  assert.match(saved, /picker\.save_file\(/);
  assert.match(saved, /picker\.pick_file\(/);
  assert.match(saved, /configurationHandle/);
  const projection = sourceSlice(saved, "fn project_document", "\nfn classify_document_bindings");
  assert.doesNotMatch(projection, /"(?:path|documentId|configurationId|yaml|planDigest|reviewHandle|executionHandle|serial)"/);
  assert.match(saved, /describeConfiguration/);
  assert.match(saved, /Some\(false\)[\s\S]*safe\.insert/);
  assert.match(saved, /None => omitted\.push/);
});

test("portable saved state excludes generated plan and device authority", () => {
  const saved = read("src-tauri/src/saved_configurations.rs");
  const createRequest = sourceSlice(
    saved,
    "pub struct CreateSavedConfigurationRequest",
    "\n\n#[derive(Debug, Deserialize)]",
  );
  assert.match(createRequest, /device_plan: String/);
  assert.match(createRequest, /selected_recipes: Vec<String>/);
  assert.match(createRequest, /bindings: HashMap<String, Value>/);
  assert.doesNotMatch(createRequest, /\b(?:plan|digest|review|execution|confirmation|launch|serial|facts)\b/);
});

test("configuration failures are mapped and raw sidecar diagnostics are debug-only", () => {
  const commands = read("src-tauri/src/commands.rs");
  assert.match(
    commands,
    /\.map_err\(\|error\| configuration_sidecar_error\(&error, &exact_serial\)\)/,
  );
  assert.match(commands, /"configuration_request_invalid"/);
  assert.match(commands, /"configuration_catalog_invalid"/);
  assert.match(commands, /"configuration_validation_failed"/);
  assert.match(
    commands,
    /#\[cfg\(debug_assertions\)\]\s*eprintln!\([\s\S]*redact_internal_sidecar_error/,
  );
  assert.match(
    commands,
    /#\[cfg\(debug_assertions\)\]\s*fn redact_internal_sidecar_error/,
  );
  assert.doesNotMatch(
    commands,
    /safe_error\([^)]*(?:internal_error|exact_serial)/s,
  );
});

test("runtime startup is independent from ADB and simulation remains review-handle-only", () => {
  const app = read("src-tauri/src/lib.rs");
  const api = read("src/api.ts");
  const execution = read("src-tauri/src/execution.rs");
  assert.ok(app.indexOf("sidecar.initialize()") < app.indexOf("AdbManager::new"));
  assert.match(api, /startSimulatedExecution: \(reviewHandle: string\)/);
  assert.doesNotMatch(api, /startSimulatedExecution:[\s\S]{0,180}\b(?:plan|planDigest|mode|serial|catalog)\b/);
  const dryRunStartOffset = execution.indexOf("pub(crate) fn request_dry_run_start");
  const dryRunStartEnd = execution.indexOf("\n}\n", dryRunStartOffset);
  const dryRunStart = execution.slice(dryRunStartOffset, dryRunStartEnd);
  assert.match(dryRunStart, /"mode": "dry_run"/);
  assert.match(dryRunStart, /runtime_request\(runtime, "startExecution", payload\)/);
  assert.match(dryRunStart, /get\("reviewAuthorityId"\)/);
  assert.match(execution, /pub fn start_simulated_execution\(\s*review_handle: String,/);
  assert.doesNotMatch(execution, /apply_device/);
});

test("real execution is default-disabled with compile-time-only enablement", () => {
  const app = read("src/App.tsx");
  const api = read("src/api.ts");
  const appBackend = read("src-tauri/src/lib.rs");
  const reviewStep = read("src/ReviewStep.tsx");
  const cargo = read("src-tauri/Cargo.toml");
  const execution = read("src-tauri/src/execution.rs");
  const packageJsonSource = read("package.json");
  const scripts = JSON.parse(packageJsonSource).scripts;
  const types = read("src/types.ts");
  const featuresSection = sourceSlice(cargo, "[features]", "\n[build-dependencies]");

  assert.match(featuresSection, /^default\s*=\s*\[\s*\]\s*$/m);
  assert.match(featuresSection, /^real-execution\s*=\s*\[\s*\]\s*$/m);
  assert.match(
    execution,
    /pub struct ExecutionCapabilities \{\s*pub real_execution_compiled: bool,\s*pub platform_tools_status: PlatformToolsStatus,\s*pub executor_readiness: ExecutorReadiness,\s*\}/,
  );
  assert.match(
    execution,
    /pub async fn get_execution_capabilities\(\s*state: State<'_, AppState>,\s*\) -> Result<ExecutionCapabilities, String>/,
  );
  const capabilityCommand = sourceSlice(
    execution,
    "pub async fn get_execution_capabilities",
    "\nfn execution_capabilities_unavailable",
  );
  assert.match(capabilityCommand, /if !cfg!\(feature = "real-execution"\)/);
  assert.match(capabilityCommand, /\.readiness_snapshot\(\)/);
  assert.match(capabilityCommand, /tauri::async_runtime::spawn_blocking/);
  assert.match(capabilityCommand, /generations\.matches\(current_adb_revision, current_runtime_generation\)/);
  assert.doesNotMatch(
    capabilityCommand,
    /listAdbDevices|probeDevice|startExecution|adb\s+devices|start-server|reconnect|std::env/,
  );
  assert.match(
    execution,
    /fn execution_capabilities_unavailable\(\) -> String \{\s*safe_error\(\s*"execution_capabilities_unavailable"/,
  );
  assert.doesNotMatch(
    capabilityCommand,
    /safe_error\(\s*"(?!execution_capabilities_unavailable)/,
  );
  assert.match(appBackend, /execution::get_execution_capabilities,/);
  assert.doesNotMatch(`${execution}\n${appBackend}\n${api}`, /get_real_execution_availability/);
  assert.match(
    api,
    /executionCapabilities: \(\) =>\s*invoke<ExecutionCapabilities>\("get_execution_capabilities"\)/,
  );
  assert.match(
    types,
    /export interface ExecutionCapabilities \{\s*readonly realExecutionCompiled: boolean;\s*readonly platformToolsStatus: PlatformToolsStatus;\s*readonly executorReadiness: ExecutorReadiness;\s*\}/,
  );
  assert.match(types, /export type PlatformToolsStatus =\s*\| "notApplicable"\s*\| "ready"\s*\| "notFound"\s*\| "invalid"\s*\| "checkFailed";/);
  assert.match(types, /export type ExecutorReadiness =\s*\| "notCompiled"\s*\| "ready"\s*\| "blocked"\s*\| "unknown";/);

  const startCommand = sourceSlice(
    execution,
"async fn start_real_execution_with_confirmation",
"\nfn native_configuration_write_intent_for_current_session",
  );
  assert.match(startCommand, /if !cfg!\(feature = "real-execution"\)/);
assert.ok(
  startCommand.indexOf("if !cfg!") < startCommand.indexOf("let request = parse_real_start_request"),
);
assert.ok(
  startCommand.indexOf("if !cfg!") < startCommand.indexOf("ExecutionStartReservation::reserve"),
);

  assert.doesNotMatch(
    `${execution}\n${packageJsonSource}`,
    /EMUCHEF_(?:ENABLE|ALLOW)_REAL_EXECUTION|--(?:enable-)?real-execution|std::env::args(?:_os)?\(/,
  );

  assert.deepEqual(commandTokens(scripts["tauri:dev:real"]).slice(0, 2), ["tauri", "dev"]);
  assert.ok(commandFeatures(scripts["tauri:dev:real"]).has("real-execution"));
  assert.equal(commandFeatures(scripts.tauri).has("real-execution"), false);
  assert.equal(commandFeatures(scripts["tauri:dev"]).has("real-execution"), false);

  const productionScriptNames = Object.keys(scripts).filter((name) =>
    name.split(":").some((segment) => ["build", "bundle", "release"].includes(segment)),
  );
  assert.ok(productionScriptNames.length > 0);
  for (const name of productionScriptNames) {
    assert.equal(commandFeatures(scripts[name]).has("real-execution"), false, `${name} must remain simulation-only`);
  }

  const realExecutionScriptNames = Object.entries(scripts)
    .filter(([, command]) => command.includes("real-execution"))
    .map(([name]) => name);
  assert.deepEqual(
    new Set(realExecutionScriptNames),
    new Set(["tauri:dev:real", "tauri:dev:phase6d6-ui-smoke"]),
  );

  assert.match(
    app,
    /\[executionCapabilities, setExecutionCapabilities\] = useState<ExecutionCapabilities \| null>\(null\)/,
  );
  assert.match(app, /api\.executionCapabilities\(\)/);
  assert.doesNotMatch(app, /executionCapabilities\(\)\.catch|realExecutionCompiled:\s*false/);
  assert.doesNotMatch(
    `${app}\n${api}`,
    /localStorage|sessionStorage|URLSearchParams|import\.meta\.env|process\.env/,
  );
  assert.match(reviewStep, /\{simulationReview && \([\s\S]{0,420}>\s*\{executionStarting \? "Starting simulation…" : "Start simulation"\}/);
  assert.match(reviewStep, /\{realExecutionCompiled && realReview && \([\s\S]{0,260}>\s*Apply to Device\s*<\/button>/);
  assert.match(app, /mode: mode === "simulated" \? "dry_run" : "real"/);
  assert.match(app, /activeDialog\?\.payload\.kind === "real-execution" && workflow\.review/);

  const readinessProbe = sourceSlice(
    read("src-tauri/src/adb.rs"),
    "impl AdbReadinessSnapshot",
    "\nfn secure_open_zip",
  );
  assert.match(readinessProbe, /validate_current_install/);
  assert.doesNotMatch(
    readinessProbe,
    /"devices"|"start-server"|"reconnect"|listAdbDevices|probeDevice|startExecution/,
  );

  const realStart = sourceSlice(
    execution,
    "fn start_real_execution_inner",
    "\nfn request_real_start",
  );
  assert.match(realStart, /revalidated_adb_runtime_snapshot\(state, expected_adb\)/);
  assert.ok(
    realStart.indexOf("revalidated_adb_runtime_snapshot") < realStart.indexOf('"listAdbDevices"'),
  );
  assert.doesNotMatch(realStart, /ExecutionCapabilities|platform_tools_status|executor_readiness/);
});

test("the Phase 6C qualification catalog is fixed, debug-only, and fully gated", () => {
  const catalog = read("src-tauri/src/catalog.rs");
  const packageJson = read("package.json");
  const gatedResolution = sourceSlice(
    catalog,
    '#[cfg(all(debug_assertions, feature = "real-execution"))]',
    "\n        let (root, source_id, version) = resolved;",
  );

  assert.match(gatedResolution, /EMUCHEF_RUN_REAL_ADB_TESTS/);
  assert.match(gatedResolution, /EMUCHEF_PHASE_6C_QUALIFICATION_CATALOG/);
  assert.match(gatedResolution, /tests\/fixtures\/phase-6c\/non-root\/recipe/);
  assert.match(gatedResolution, /\.app_cache_dir\(\)/);
  assert.match(gatedResolution, /"emuchef\.phase6c\.qualification"/);
  assert.match(gatedResolution, /"phase6c-qualification-1"/);
  assert.doesNotMatch(gatedResolution, /std::env::args|URLSearchParams|localStorage|sessionStorage/);
  assert.doesNotMatch(packageJson, /EMUCHEF_PHASE_6C_QUALIFICATION_CATALOG/);
});

test("accessible fallbacks and technical details cannot expose protected data", () => {
  const fallback = read("src/ErrorBoundary.tsx");
  const app = read("src/App.tsx");
  const supportPanel = read("src/SupportPanel.tsx");
  const fallbackView = sourceSlice(fallback, "export function FrontendErrorFallback", "\n\n/** Top-level boundary");
  assert.doesNotMatch(fallbackView, /error\.(?:message|stack)|String\(error\)|console\.|serial|handle|path|raw/i);
  assert.match(fallbackView, /Reload EmuChef safely/);
  assert.match(app, /<summary>Technical details<\/summary>[\s\S]{0,200}<code>\{diagnostic\.code\}/);
  assert.match(supportPanel, /\{outcome\.supportCode && \([\s\S]{0,300}<code>\{outcome\.supportCode\}<\/code>/);
  assert.doesNotMatch(supportPanel, /outcome\.code|Technical details/);
  assert.doesNotMatch(supportPanel, /<code>\{(?:entry\.cacheEntryHandle|outcome\.entryHandle)\}<\/code>|>\{(?:entry\.cacheEntryHandle|outcome\.entryHandle)\}</);
});

test("execution policy stays automatic while full Client checks require explicit dispatch", () => {
  const workflow = read("../../.github/workflows/emuchef-execution-feature-matrix.yml");
  const macos = read("../../.github/workflows/emuchef-macos-qualification.yml");
  for (const source of [workflow, macos]) {
    assert.match(source, /^permissions:\s*\n\s*contents: read$/m);
    assert.doesNotMatch(
      source,
      /tauri build[^\n]*real-execution|package:macos[^\n]*real-execution|release[^\n]*--features real-execution/,
    );
  }
  assert.match(workflow, /^name: EmuChef execution feature matrix$/m);
  assert.match(workflow, /^  security-policy:\s*$/m);
  assert.match(workflow, /npm --prefix apps\/emuchef-app run test:security/);
  assert.doesNotMatch(workflow, /rust-feature-matrix:|run (?:typecheck|lint|test)$/m);
  const backend = sourceSlice(workflow, "product-behavior:", "native-engine-matrix:");
  assert.match(backend, /cargo test --locked --manifest-path crates\/emuchef-rust-backend\/Cargo\.toml/);
  assert.match(backend, /Rust-produced target and report-only candidates pass Node recorders/);

  const react = sourceSlice(macos, "frontend-behavior:", "rust-feature-matrix:");
  const tauri = macos.slice(macos.indexOf("rust-feature-matrix:"));
  for (const job of [react, tauri]) {
    assert.match(job, /^[\w-]+:\n    if: github\.event_name == 'workflow_dispatch'$/m);
  }
  for (const command of ["typecheck", "lint", "test"]) {
    assert.ok(react.includes(`npm --prefix apps/emuchef-app run ${command}\n`));
  }
  assert.match(tauri, /^\s*fail-fast: false$/m);
  assert.match(tauri, /configuration: simulation-only\s*\n\s*cargo_arguments: --no-default-features/);
  assert.match(
    tauri,
    /configuration: real-execution\s*\n\s*cargo_arguments: --no-default-features --features real-execution/,
  );
  assert.match(
    tauri,
    /cargo check --locked --manifest-path apps\/emuchef-app\/src-tauri\/Cargo\.toml \$\{\{ matrix\.cargo_arguments \}\}/,
  );
  assert.match(
    tauri,
    /cargo test --locked --manifest-path apps\/emuchef-app\/src-tauri\/Cargo\.toml \$\{\{ matrix\.cargo_arguments \}\}/,
  );
  assert.match(
    tauri,
    /cargo fmt --manifest-path apps\/emuchef-app\/src-tauri\/Cargo\.toml -- --check/,
  );
  for (const path of [
    "crates/emuchef-rust-backend/**",
    "apps/emuchef-app/**",
    "docs/manual/phase-6c-1-non-root-executor-qualification.md",
    "scripts/build-phase-6c-android-fixture.sh",
    "tools/phase-6c-fixture.mjs",
    "tools/phase-6c-fixture.test.mjs",
    "tests/fixtures/phase-6c/non-root/**",
    ".github/workflows/emuchef-execution-feature-matrix.yml",
  ]) {
    assert.match(workflow, new RegExp(path.replaceAll(".", "\\.").replaceAll("**", "\\*\\*")));
  }
});

test("automatic qualification guards shared state, restricted startup and the first package", () => {
  const macos = read("../../.github/workflows/emuchef-macos-qualification.yml");
  const packaging = sourceSlice(macos, "package-qualification:", "restricted-sidecar-build:");
  const sidecar = sourceSlice(macos, "restricted-sidecar-build:", "shared-safety:");
  const safety = sourceSlice(macos, "shared-safety:", "frontend-behavior:");
  for (const job of [sidecar, safety, packaging.split("Build and qualify second")[0]]) {
    assert.doesNotMatch(job, /^\s*if:|continue-on-error:/m);
  }
  assert.match(sidecar, /EMUCHEF_RESTRICTED_EXECUTION_BUILD: "1"/);
  assert.match(sidecar, /restricted-sidecar-handshake-smoke\.mjs/);
  assert.match(safety, /for mode in simulation-only real-execution/);
  assert.match(safety, /--lib .* -- --exact /);
  assert.match(safety, /grep -Fxc "test \$name \.\.\. ok"/);
  const tests = [...safety.matchAll(/^ +([\w:]+::tests::\w+)$/gm)].map((match) => match[1]);
  assert.equal(tests.length, 56);
  assert.equal(new Set(tests).size, tests.length);
  assert.match(packaging, /run test:packaging/);
  assert.match(packaging, /run test:sidecar-packaging/);
  assert.match(packaging, /package:macos:qualify -- --manifest "[^"]+first\.json"/);
  for (const step of ["Build and qualify second local artifact", "Compare normalized content"]) {
    assert.ok(packaging.includes(`- name: ${step}\n        if: github.event_name == 'workflow_dispatch'\n`));
  }
  assert.match(packaging, /package:macos:compare .*first\.json.*second\.json.*comparison\.json/);
  assert.match(packaging, /Build and qualify first local artifact\n +id: first\n/);
  assert.match(packaging, /Retain sanitized qualification manifests\n +if: \$\{\{ !cancelled\(\) && steps\.first\.outcome == 'success' \}\}\n +uses: actions\/upload-artifact@v7/);
  assert.match(packaging, /manifests\/\*\.json\n +if-no-files-found: error\n +retention-days: 14/);
});

test("CI workflows stay on Node 24 action runtimes and preserve Tauri compile preconditions", () => {
  const featureMatrix = read("../../.github/workflows/emuchef-execution-feature-matrix.yml");
  const macosQualification = read("../../.github/workflows/emuchef-macos-qualification.yml");
  const combinedWorkflows = `${featureMatrix}\n${macosQualification}`;

  for (const reference of [
    "actions/checkout@v4",
    "actions/setup-node@v4",
    "actions/setup-java@v4",
    "android-actions/setup-android@v3",
    "actions/upload-artifact@v4",
  ]) {
    assert.equal(combinedWorkflows.includes(reference), false, `${reference} must not remain`);
  }

  for (const reference of [
    "actions/checkout@v7",
    "actions/setup-node@v7",
    "actions/setup-java@v5",
    "android-actions/setup-android@v4",
    "actions/upload-artifact@v7",
  ]) {
    assert.equal(combinedWorkflows.includes(reference), true, `${reference} must be used`);
  }

  const androidJob = sourceSlice(featureMatrix, "android-qualification-fixture:", "security-policy:");
  assert.match(androidJob, /actions\/checkout@v7[\s\S]*?lfs: true/);

  assert.equal(macosQualification.includes('target="$(rustc --print host-tuple)"'), true);
  assert.equal(macosQualification.includes('sidecar="apps/emuchef-app/src-tauri/binaries/emuchef-${target}"'), true);
  assert.equal(macosQualification.includes("mkdir -p apps/emuchef-app/dist"), true);

  const gitignore = read("../../.gitignore");
  assert.equal(gitignore.split("\n").map((line) => line.trim()).includes("dist/"), true);
});

test("Phase 6D.6 storage recovery is allowlisted and physical evidence is gated", () => {
  const backend = read("../../crates/emuchef-rust-backend/src/execution_session.rs");
  const executor = read("../../crates/emuchef-rust-backend/src/executor.rs");
  const tauri = read("src-tauri/src/execution.rs");
  const harness = read("../../crates/emuchef-rust-backend/src/executor_real_adb_tests/physical_interruption_qualification.rs");
  const evidenceValidator = read("../../tools/phase-6d6-evidence.mjs");
  assert.match(backend, /DeviceStorageExhausted/);
  assert.match(backend, /device_storage_exhausted/);
  assert.match(executor, /DeviceStorageExhausted/);
  assert.match(tauri, /The device ran out of storage during execution/);
  assert.match(tauri, /old execution cannot resume/);
  const tauriProduction = tauri.slice(0, tauri.indexOf("#[cfg(test)]"));
  assert.doesNotMatch(tauriProduction, /private ADB output|\/data\/private/);
  assert.match(harness, /#\[ignore =/);
  assert.match(harness, /EMUCHEF_RUN_PHASE_6D6_PHYSICAL_TESTS/);
  assert.match(harness, /SENTINEL_TIMEOUT: Duration = Duration::from_secs\(10 \* 60\)/);
  assert.match(harness, /online != \[invocation\.serial\.clone\(\)\]/);
  assert.match(evidenceValidator, /device_storage_exhausted/);
  assert.match(evidenceValidator, /raw serial or private payload/);
});

test("device qualification is backend-authored, sanitized, and non-authorizing", () => {
  const app = read("src-tauri/src/lib.rs");
  const api = read("src/api.ts");
  const types = read("src/types.ts");
  const qualification = read("src-tauri/src/device_qualification.rs");
  const observation = read("src-tauri/src/device_observation.rs");
  const execution = read("src-tauri/src/execution.rs");
  const qualificationApi = sourceSlice(
    api,
    "deviceQualification:",
    "\n  checkDeviceRoot:",
  );

  assert.match(app, /mod device_qualification;/);
  assert.match(app, /device_observation::get_device_qualification,/);
  assert.match(app, /device_qualification::check_device_root,/);
  assert.match(
    qualificationApi,
    /invoke<DeviceQualificationSnapshot>\("get_device_qualification", \{ deviceHandle \}\)/,
  );
  assert.doesNotMatch(
    qualificationApi,
    /\b(?:serial|adbPath|command|plan|reviewHandle|executionHandle)\b/,
  );
  assert.match(types, /readonly root: RootQualification \| null;/);
  assert.doesNotMatch(types, /interface DeviceQualificationSnapshot[\s\S]{0,900}\bserial\b/i);
  assert.match(qualification, /RootQualificationState::CheckFailed/);
  assert.match(qualification, /RootQualificationFailureReason::UnexpectedResponse/);
  assert.match(qualification, /"checkRoot"/);
  assert.match(qualification, /check_device_root_observation/);
  assert.match(observation, /devices\.len\(\) != 1/);
  for (const passive of [qualification, observation]) {
    assert.doesNotMatch(passive, /Command::new|std::process|listAdbDevices|probeDevice|startExecution/);
  }
  // Device observation may consume committed root state, but the explicit
  // root authority stays in its dedicated product command and helpers.
  assert.doesNotMatch(
    observation,
    /check_device_root_observation|checkDeviceRoot|["']checkRoot["']|probe_root|rootProbe|check_root|root_probe/,
  );
assert.doesNotMatch(execution, /DeviceQualificationSnapshotDto/);
assert.match(
  execution,
  /"qualificationRevision": qualification\.qualification_revision/,
);
});

test("React cannot supply trusted real-execution or launch data", () => {
  const api = read("src/api.ts");
  const execution = read("src-tauri/src/execution.rs");
  const startApi = sourceSlice(api, "startRealExecution:", "\n  getRealExecution:");
  const launchApi = sourceSlice(api, "launchConfiguredApp:", "\n  pickInputPath:");
  const forbiddenFrontendFields =
    /\b(?:mode|serial|plan|planDigest|adbPath|sidecarId|executionId|package|activity|command|requestType)\b/;

  assert.match(
    startApi,
    /startRealExecution: \(reviewHandle: string, confirmation: RealExecutionConfirmation\) =>\s*invoke<RealExecutionSnapshot>\("start_real_execution", \{\s*request: \{ reviewHandle, confirmation \},\s*\}\)/,
  );
  assert.doesNotMatch(startApi, forbiddenFrontendFields);
  assert.match(
    launchApi,
    /launchConfiguredApp: \(launchActionHandle: string\) =>\s*invoke<LaunchResult>\("launch_configured_app", \{ launchActionHandle \}\)/,
  );
  assert.doesNotMatch(launchApi, forbiddenFrontendFields);

  const realStartDto = sourceSlice(
    execution,
    "#[serde(rename_all = \"camelCase\", deny_unknown_fields)]\nstruct RealExecutionStartRequest",
    "\n\n#[derive(Debug, Deserialize)]",
  );
  assert.match(
    realStartDto,
    /struct RealExecutionStartRequest \{\s*review_handle: String,\s*confirmation: RealExecutionConfirmation,\s*\}/,
  );
});

test("public React requests cannot choose privileged restriction or carry review authority", () => {
  const api = read("src/api.ts");
  const configurationApi = sourceSlice(api, "describeConfiguration:", "\n  prepareExecutionReview:");
  const reviewApi = sourceSlice(api, "prepareExecutionReview:", "\n  discardReview:");
  const startApi = sourceSlice(api, "startRealExecution:", "\n  getRealExecution:");
  const privatePolicyFields =
    /\b(?:restrict(?:ed)?PrivilegedExecution|restrict(?:ed)?_privileged_execution|privilegedExecutionRestriction|privileged_execution_restriction|restrictedExecution|reviewAuthority(?:Id)?|review_authority(?:_id)?)\b/i;

  assert.match(
    configurationApi,
    /invoke<ConfigurationDescription>\("describe_configuration", request\)/,
  );
  assert.match(reviewApi, /invoke<ReviewSummary>\("prepare_execution_review", request\)/);
  assert.match(
    startApi,
    /invoke<RealExecutionSnapshot>\("start_real_execution",\s*\{\s*request:\s*\{\s*reviewHandle,\s*confirmation,?\s*\},\s*\}\)/,
  );
  assert.doesNotMatch(api, privatePolicyFields);

  const frontendSources = fs
    .readdirSync(path.join(appDir, "src"), { recursive: true })
    .filter((entry) => typeof entry === "string" && /\.tsx?$/.test(entry))
    .map((entry) => fs.readFileSync(path.join(appDir, "src", entry), "utf8"))
    .join("\n");
  assert.doesNotMatch(
    frontendSources,
    /\b(?:restrict(?:ed)?PrivilegedExecution|restrict(?:ed)?_privileged_execution|privilegedExecutionRestriction|privileged_execution_restriction|restrictedExecution|reviewAuthority(?:Id)?|review_authority(?:_id)?)\b|\b(?:enable|disable|restrict|allow)\s+(?:privileged|root)\s+(?:execution|access)\b|\b(?:privileged|root)\s+(?:execution|access)\s+(?:mode|setting|option|toggle)\b/i,
  );
});

test("Tauri alone constructs the fixed real-mode sidecar request", () => {
  const execution = read("src-tauri/src/execution.rs");
  const trustedRequest = sourceSlice(execution, "fn request_real_start", "\nfn bind_real_start_result");
  const realModeOccurrences = execution.match(/"mode": "real"/g) ?? [];

  assert.equal(realModeOccurrences.length, 1);
  assert.match(trustedRequest, /request_with_trusted_claims\(\s*"startExecution",/s);
  assert.match(
    trustedRequest,
    /authorization\.map\(NativeConfigurationWriteAuthorization::into_claim\)/,
  );
  assert.match(trustedRequest, /"plan": review\.response\.get\("plan"\)/);
  assert.match(trustedRequest, /"planDigest": review\.plan_digest/);
  assert.match(trustedRequest, /"mode": "real"/);
  assert.match(trustedRequest, /"targetDevice": review\.target/);
  assert.doesNotMatch(trustedRequest, /std::env|http|remote|device.*enabled|enabled.*device/i);
});

test("recovery persistence is fixed-path, strict, and schema-sensitive", () => {
  const frontend = read("src/App.tsx");
  const app = read("src-tauri/src/lib.rs");
  const api = read("src/api.ts");
  const recovery = read("src-tauri/src/recovery.rs");
  const productionRecovery = recovery.slice(0, recovery.indexOf("#[cfg(test)]"));
  const stageApi = sourceSlice(api, "stageRecoveryDraft:", "\n  deferRecoveryDraft:");

  assert.match(app, /app_data\.join\("recovery-draft\.json"\)/);
  assert.match(app, /app_data\.join\("session-active\.marker"\)/);
  assert.doesNotMatch(stageApi, /(?:recovery|draft|marker)(?:File)?Path|executionHandle|reviewHandle|deviceHandle/);
  assert.match(recovery, /serde\(rename_all = "camelCase", deny_unknown_fields\)/);
  assert.match(productionRecovery, /self\.sensitivity\.get\(&key\)\.copied\(\) == Some\(false\)/);
  assert.doesNotMatch(
    productionRecovery,
    /Regex|to_(?:ascii_)?lowercase|contains\("(?:password|token|credential|apiKey)"\)/,
  );
  assert.doesNotMatch(productionRecovery, /secret-value|masked|hash(?:ed)?_value/i);
  assert.match(frontend, /activeDialog\?\.payload\.kind === "recovery"/);
  assert.match(frontend, />Restore<\/button>/);
  assert.match(frontend, />Discard<\/button>/);
  assert.match(frontend, />Not now<\/button>/);
  assert.match(frontend, /onDismiss=\{\(\) => dialogController\.settle\(activeDialog\.id, "not-now"\)\}/);
  assert.ok(frontend.indexOf("await offerRecovery(session.recovery)") < frontend.indexOf("setStartupReady(true)"));
});

test("Phase 6D.6 UI-smoke qualification is gate-first and exposes only opaque handles", () => {
  const bridge = read("src-tauri/src/phase6d6_ui_smoke.rs");
  const lib = read("src-tauri/src/lib.rs");
  const api = read("src/api.ts");
  const main = read("src/main.tsx");
  const shell = read("src/Phase6d6UiSmoke.tsx");
  const packageJson = read("package.json");
  const scripts = JSON.parse(packageJson).scripts;

  assert.equal((bridge.match(/#\[tauri::command\]/g) ?? []).length, 3);
  assert.match(bridge, /EMUCHEF_RUN_REAL_ADB_TESTS/);
  assert.match(bridge, /EMUCHEF_PHASE_6D6_UI_SMOKE/);
  assert.match(bridge, /cfg!\(debug_assertions\)/);
  assert.match(bridge, /cfg!\(feature = "real-execution"\)/);
  assert.doesNotMatch(
    bridge,
    /runtime_request|startExecution|reserve_start|ExecutorRunner|listAdbDevices|start_real_execution|get_real_execution|cancel_real_execution|launch_configured_app/,
  );
  assert.doesNotMatch(bridge, /std::env::args|URLSearchParams|localStorage|sessionStorage/);

  assert.match(lib, /phase6d6_ui_smoke::phase6d6_ui_smoke_status,/);
  assert.match(lib, /phase6d6_ui_smoke::phase6d6_ui_smoke_load_projection,/);
  assert.match(lib, /phase6d6_ui_smoke::phase6d6_ui_smoke_capture,/);
  assert.match(lib, /app\.manage\(phase6d6_ui_smoke::Phase6d6UiSmokeStore::default\(\)\)/);

  const statusApi = sourceSlice(api, "phase6d6UiSmokeStatus:", "\n  phase6d6LoadProjection:");
  const loadApi = sourceSlice(api, "phase6d6LoadProjection:", "\n  phase6d6Capture:");
  const captureApi = sourceSlice(api, "phase6d6Capture:", "\n  deviceQualification:");
  assert.match(statusApi, /invoke<Phase6d6UiSmokeStatus>\("phase6d6_ui_smoke_status"\)/);
  assert.match(
    loadApi,
    /invoke<Phase6d6LoadedProjection>\("phase6d6_ui_smoke_load_projection", \{ bindingHandle \}\)/,
  );
  assert.match(
    captureApi,
    /invoke<Phase6d6UiCaptureResult>\("phase6d6_ui_smoke_capture", \{\s*projectionHandle,\s*uiRepetition,\s*\}\)/,
  );
  assert.doesNotMatch(
    `${statusApi}\n${loadApi}\n${captureApi}`,
    /\b(?:path|serial|issueCode|scenario|buildDigest|recordDigest|traceDigest|runId|evidencePath|commit)\b/i,
  );

  assert.match(main, /api\s*\.phase6d6UiSmokeStatus\(\)/);
  assert.ok(main.indexOf("phase6d6UiSmokeStatus") < main.indexOf("<App"));
  assert.match(
    main,
    /status\.enabled \? \{ kind: "qualification", status \} : \{ kind: "app" \}/,
  );
  assert.match(main, /<Phase6d6UiSmoke status=\{state\.status\} \/>/);
  assert.match(main, /EmuChef could not start safely/);
  assert.doesNotMatch(main, /process\.env|import\.meta\.env|localStorage|sessionStorage/);

  assert.match(shell, /api\.phase6d6Capture\(loaded\.projectionHandle, uiRepetition\)/);
  assert.match(shell, /data-development-qualification="phase6d6-ui-smoke"/);
  assert.doesNotMatch(
    shell,
  /startRealExecution|launchConfiguredApp|executionCapabilities|pollDevices|probeDevice|prepareExecutionReview/,
  );

  const qualificationScript = scripts["tauri:dev:phase6d6-ui-smoke"];
  assert.match(qualificationScript, /phase6d6:ui-smoke:preflight/);
  assert.ok(qualificationScript.includes("EMUCHEF_RUN_REAL_ADB_TESTS=1"));
  assert.ok(qualificationScript.includes("EMUCHEF_PHASE_6D6_UI_SMOKE=1"));
  assert.ok(commandFeatures(qualificationScript).has("real-execution"));
  assert.equal(scripts["tauri:dev:real"].includes("EMUCHEF_PHASE_6D6_UI_SMOKE"), false);
  assert.match(scripts["phase6d6:ui-binding-index"], /--regenerate-ui-binding-index/);
  assert.match(scripts["phase6d6:ui-smoke:preflight"], /phase-6d6-evidence\.mjs/);
});
