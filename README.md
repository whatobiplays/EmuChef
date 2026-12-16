# EmuChef

EmuChef's accepted target architecture is a reusable Rust Engine called in
process by an internal Operator CLI for development and qualification. The CLI
supports operator guidance, scriptable workflows, structured results, and
meaningful errors; it is not a consumer product or an independently approved
distribution target. Nontechnical users' product requirements remain in force
for a future GUI, whose scope is reevaluated after Engine completion.
The repository also contains React/Tauri graphical applications; both are
frozen and retired from active supported use.

Under [ADR 0015](docs/adr/0015-verified-direct-copy-over-ordinary-adb.md), the planned ROM workflow will skip matching files
and verify each direct write by size and Android SHA-256. Space estimates
are advisory. Some files may succeed while others fail. An interrupted
overwrite can lose the original. EmuChef keeps no content backup.
This workflow awaits implementation and qualification.

> **Current target:** The Engine and Operator CLI architecture is defined in
> [ADR 0014](docs/adr/0014-rust-engine-and-operator-cli-ownership.md). This
> README's graphical application and package sections describe as-built code and
> historical evidence. They do not establish active GUI support or a release
> target. Initial native Engine behavior qualification covers macOS ARM64,
> Windows x86-64, and Linux x86-64; it does not promise release support.

**Product requirements:** [EmuChef requirements](docs/product/emuchef-requirements.md)
**Delivery specification:** [Reviewed setup and OEM-assisted execution](docs/superpowers/specs/2026-10-25-emuchef-proper-delivery-spec.md) ([GitHub reference spec #67](https://github.com/whatobiplays/EmuChef/issues/67); not a new delivery ticket).
(accepted Q1–Q83 and UX-1 A), the [product charter](PRODUCT.md), and
[ADRs](docs/adr/). **Qualification and release obligations:**
[carry-forward register](docs/product/qualification-obligations.md), original
phase evidence and machine validators. The
[product roadmap](docs/product/product-roadmap.md) is now **historical**, not
the live work queue. The [EmuChef wayfinder map](https://github.com/whatobiplays/EmuChef/issues/43) published in T02 is the sole
active priority/status/dependency tracker after publication. A local document
is not a published GitHub file until committed and pushed separately.

The existing EmuChef GUI (`apps/emuchef-app`) and Config Editor
(`apps/config-editor`) are separate as-built clients over a shared Rust runtime.
Retain their source and authored data. Do not add features, bug fixes,
compatibility maintenance, or API adaptations. Accepted generated-config, SD
location, OEM root-script, and recovery requirements are not claims that the
Engine implements or qualifies those behaviors.

## Runtime

**As built:** Rust is the sole product runtime. It owns the `emuchef` CLI, authored-data
validation, planning, execution, real-ADB apply, the editor document protocol,
and the JSONL sidecar used by Tauri. The retired Python implementation, tests,
package metadata, and entrypoints are absent from the repository. Python is not
a product, development, test, packaging, or release prerequisite.
The accepted Engine and in-process Operator CLI target is not implemented yet;
no pre-v1 CLI, schema, or sidecar compatibility is promised.
The canonical repository policy and evidence checklist are documented in
[Phase 4A Python runtime retirement](docs/product/phase-4a-python-runtime-retirement.md).

Build and test the CLI:

```bash
cargo build --manifest-path crates/emuchef-rust-backend/Cargo.toml
cargo test --manifest-path crates/emuchef-rust-backend/Cargo.toml
./crates/emuchef-rust-backend/target/debug/emuchef --help
```

Typical CLI flow:

```bash
./crates/emuchef-rust-backend/target/debug/emuchef validate \
  authored/recipes/app.retroarch.provision.yaml \
  --authored-root authored
./crates/emuchef-rust-backend/target/debug/emuchef plan \
  --authored-root authored \
  --device-plan ayaneo.pocket_s_mini.base \
  --output /tmp/emuchef-plan.yaml
./crates/emuchef-rust-backend/target/debug/emuchef apply \
  --plan-file /tmp/emuchef-plan.yaml \
  --dry-run
```

Mutating apply requires ADB and should be run only against a safe test device.

Runtime recipe inputs can be supplied directly or loaded from a persisted user
configuration. The canonical contract, CLI examples, configuration-root rules,
and side-effect-free discovery and planning operations are documented in
[runtime recipe configuration](docs/architecture/runtime-recipe-configuration.md).

The Rust sidecar also implements the additive Phase 0 contract used by the
end-user application: resolved catalog inventory, canonical reviewed-plan
digests, target-bound real and simulated execution, retained recipe-grouped
reports, ordered incremental events, and cooperative cancellation. Filesystem
roots are configured when the sidecar starts. Execution has no rollback or
device-state undo. See the
[Phase 0 runtime contracts](docs/product/phase-0-runtime-contracts.md).

## Developer cleanup

`make clean-preview` checks the current Git worktree, lists eligible artifacts,
estimates their sizes, and leaves the checkout unchanged. `make clean` removes
recognized untracked Cargo build/test intermediates from the three worktree-local
Tauri/backend target trees, plus each app's untracked
`src-tauri/gen/schemas/desktop-schema.json` when present. Cargo cleanup is limited
to recognized files under `.fingerprint`, `build`, `deps`, and `incremental` in
`debug` and `release` profiles. A cross-target profile is eligible only when its
target-directory name has the canonical Rust target shape and uses a recognized
standard architecture and vendor. Unknown Cargo-shaped directories are reported
as skipped and remain in place. Cleanup keeps target roots, the pending backend
freshness marker, tracked files, unknown content, and every
`target/**/bundle/**` tree.

Default cleanup removes the obsolete
`crates/emuchef-rust-backend/target/.emuchef-cargo-test-source.sha256` digest
stamp and preserves its `.pending` marker. `backend-test-fresh` uses `.pending`
to invalidate Cargo test artifacts, then clears it only after `cargo clean`
succeeds and records a fresh digest.

`make clean-deep` is a separate opt-in action. It prints a warning and preview,
then removes untracked regular files under both apps' `node_modules` roots,
including nested `.gitignore` files, and recognized files under their `dist` output. This
includes package metadata and extensionless native executables. Tracked
descendants and nested `.git` metadata are preserved.
Symlink candidates are skipped and reported without following or removing them,
including package links and npm executable entries under `node_modules/.bin`.
It also removes prepared Tauri sidecar
copies named
`binaries/emuchef-<target-triple>` for non-Windows targets or
`binaries/emuchef-<target-triple>.exe` for Windows targets, together with their
`.metadata.json` files. Invalid platform-extension combinations and near-match
names remain in place.
Tracked files, `.gitignore` files, and unknown content remain in place under
`dist` and sidecar output directories.

Deep cleanup removes each app's exact `make ensure-deps` stamp:
`apps/emuchef-app/node_modules/.emuchef-deps-stamp` and
`apps/config-editor/node_modules/.emuchef-deps-stamp`. This makes the next
`make ensure-deps` run `npm ci` for the missing dependency tree. The app `build`
scripts regenerate `dist`. Regenerate a development sidecar with
`npm --prefix apps/emuchef-app run sidecar:dev` or
`npm --prefix apps/config-editor run sidecar:dev`. Release packaging uses the
corresponding `sidecar:build` script. Default `make clean` retains
`node_modules`, `dist`, sidecars, generated metadata, and dependency-install
stamps.

All cleanup paths are anchored to the current worktree. Cleanup preserves release
bundles and manifests, `release-artifacts/**`, `docs/testing/**`,
`docs/qualification/**`, `docs/release/**`, evidence, snapshots, fixtures,
authored content, `.emuchef_cache`, `.emuchef_runtime/**`, freshness markers,
tracked files, and unknown entries outside deep-cleaned `node_modules` roots.
The obsolete Cargo freshness digest is
removed by default cleanup; the `.pending` marker is preserved until
`backend-test-fresh` successfully cleans the backend Cargo artifacts. Cleanup
does not build, test, install, download,
or use the network. `make clean` is not guaranteed safe while builds or tests are
running; run cleanup only after builds, tests, development servers, and
packaging are idle.

## End-User App (frozen as-built implementation)

The existing Apple Silicon end-user app includes a user-triggered Updates dialog for
signed fixed-origin release discovery and manual DMG delivery. Rust validates
one bounded canonical Ed25519-signed manifest and can open only its retained
newer stable DMG URL in the default browser after safety revalidation. React
receives no URL, key, signature, path, or opener authority. Production trust is
currently fail-closed and unconfigured; hosting, reviewed endpoint/key pinning,
credentialed release metadata, and clean-Mac manual replacement evidence are
still required. This is not an in-place updater, and EmuChef never downloads,
installs, replaces, or restarts itself.

```bash
npm --prefix apps/emuchef-app install
npm --prefix apps/emuchef-app run tauri:dev
```

`apps/emuchef-app` launches and negotiates the Rust sidecar independently of
ADB availability. The app provides Connect Device, Confirm Device, Choose
Setup, Provide Inputs, Review Plan, and Simulated Run. Ordinary builds execute
only the retained reviewed plan through fake-device dry-run adapters; this
makes no real device changes and is not real-device evidence. Guarded
real-device execution is implemented but unavailable unless a release build is
explicitly compiled with the default-off `real-execution` feature.

The implemented, default-disabled trust boundary for the real-device workflow
is documented in the
[Phase 2B guarded real-execution contract](docs/product/phase-2b-guarded-real-execution.md).
Platform-specific packaged-device evidence, privacy/security approval, an
operator runbook, and a separate release decision remain required before any
release build enables it. Execution-history persistence, resume, rollback, and
remote catalog paths remain unavailable.

Phase 3A adds named portable saved configurations and a private recent-file
index to the end-user app. A saved configuration contains a selected
device-plan reference, selected recipes, and user bindings, not a generated
execution plan or runtime authority. Opening or reusing one always performs a
fresh device probe, validation, description, plan generation, and review. See
the [Phase 3A contract](docs/product/phase-3a-saved-configurations.md).

Phase 3B adds a Support & Storage panel with a bounded sanitized local
diagnostics ZIP and opaque management of the app-owned artifact cache. The
end-user app injects its application-data cache root without changing backend,
CLI, or config-editor defaults. Cache payloads and optional metadata are one
logical entry. See the
[Phase 3B contract](docs/product/phase-3b-support-diagnostics-and-cache.md).

Phase 3C adds keyboard-complete interaction, semantic landmarks and
collections, accessible validation and progress, bounded live announcements,
focus-contained dialogs with exactly-once safe teardown, deterministic focus
fallbacks, reduced-motion and forced-colors handling, and narrow-window/zoom
resilience. It changes React presentation only; Rust and trusted Tauri retain
all runtime, device, file, diagnostics, cache, and execution authority. See the
[Phase 3C contract](docs/product/phase-3c-accessibility-and-interaction-resilience.md).

Phase 3D adds one bounded, atomic, app-owned recovery draft for dirty portable
intent. Startup offers Restore, Discard, or Not now before device selection;
Not now retains the draft for a future launch, while newer dirty intent
atomically supersedes it. Recovery excludes all runtime authority and omits
sensitive binding values according to authored input metadata. See the
[Phase 3D contract](docs/product/phase-3d-crash-safe-draft-restoration.md).

Phase 3E records the end-user app's thin Apple Silicon macOS package process.
The historical local path built an ad-hoc-signed app and DMG, verified their
sidecar, resources, metadata, signatures, capabilities, and path independence,
and runs a clean copied-app probe. Its sanitized manifest distinguishes
normalized semantic repeatability from per-build raw artifact hashes; it does
not claim byte-identical signed apps or DMGs. See the
[Phase 3E contract](docs/product/phase-3e-macos-packaging-and-release-readiness.md).

Android SDK Platform-Tools is a user-supplied prerequisite. EmuChef does not
bundle or download it. The app links to Google's official page and can import a
macOS Platform-Tools ZIP through a native picker into validated application
data. See the [Phase 1 review contract](docs/product/phase-1-read-only-app.md),
the [Phase 2A simulated execution contract](docs/product/phase-2a-simulated-execution.md),
and [Platform-Tools import policy](docs/product/platform-tools-import.md).

Rust authors the end-user app's execution-capability projection. Ordinary
builds report real execution as not compiled, Platform-Tools as not applicable,
and the executor as not compiled. The intentional `tauri:dev:real` command
reports real execution as compiled and performs a fresh, bounded local
validation of the resolved managed or development Platform-Tools installation
before reporting typed Platform-Tools and executor readiness. This diagnostic
does not list devices, start the ADB server, authorize execution, or replace
the independent validation performed when guarded real execution starts.
Readiness refreshes after app-service restart and managed Platform-Tools
install, replacement, or removal without exposing executable paths or command
output to React.

## Config Editor (frozen as-built implementation)

```bash
cd apps/config-editor
npm install
npm run check:rust-runtime
npm run tauri dev
```

The editor launches the Rust `emuchef --sidecar` process. No alternate backend
or backend selector exists.

## As-built implementation and evidence

Artifact resolution supports absolute `file://`, HTTP, and HTTPS URLs. Network
downloads use strict Rustls verification, bounded redirects and timeouts,
same-directory partial files, and no-clobber cache publication. Developer ID
signing, hardened runtime, app and DMG notarization, stapling, and local
Gatekeeper validation are complete for the recorded Config Editor macOS release
artifacts. The end-user app has historical Apple Silicon ad-hoc packaging
evidence and an explicit credentialed verification path, but it has no recorded
Developer ID, notarization, stapling, Gatekeeper, or clean-Mac evidence. These
records apply only to their exact artifacts. No Engine or Operator CLI release
target is approved. The packaged frontend
uses a local-only production CSP. The
completed local and HTTP(S) device run is
recorded in the
[2026-07-11 RetroArch evidence](docs/release/evidence/real-device-retroarch-2026-07-11.md).

See [runtime ownership](docs/architecture/runtime-ownership.md), the
[planner/executor architecture](docs/architecture/planner-executor.md),
[runtime recipe configuration](docs/architecture/runtime-recipe-configuration.md),
[Phase 1 read-only app](docs/product/phase-1-read-only-app.md),
[Phase 2A simulated execution](docs/product/phase-2a-simulated-execution.md),
[Phase 2B guarded real execution](docs/product/phase-2b-guarded-real-execution.md),
and [release readiness](docs/release/release-readiness.md). Real-device evidence is
collected with the [RetroArch validation runbook](docs/manual/real-device-retroarch-validation.md),
and packaged macOS evidence uses the
[Config Editor validation runbook](docs/manual/macos-packaged-gui-validation.md).
End-user app packaging follows the
[Phase 3E packaging contract](docs/product/phase-3e-macos-packaging-and-release-readiness.md).
The completed Developer ID and notarization result is recorded in the
[macOS signing evidence](docs/release/evidence/macos-signing-notarization-2026-07-11.md),
and releases follow the
[signing and notarization runbook](docs/manual/macos-signing-notarization.md).
