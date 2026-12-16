# Product

<!-- impeccable:product-schema 1 -->

## Platform

desktop

The target architecture is a reusable Rust Engine with an in-process Operator
CLI for development and qualification. The CLI is an internal operator tool,
not a consumer product or an independently approved distribution target.
Nontechnical users' product requirements remain in force for a future GUI; GUI
scope is reevaluated after Engine completion. Initial native behavior
qualification covers macOS ARM64, Windows x86-64, and Linux x86-64. These host
targets do not establish release support or production execution eligibility.
The existing React/Tauri applications are frozen and retired from active
supported use. EmuChef is not a web-hosted service.

## Users

### EmuChef proper

Nontechnical Android handheld owners configuring one connected supported
device through a future approved GUI. Their requirements include visible
recommendations, storage and content choices, app-specific settings, mandatory
review, qualified execution, and truthful recovery and reporting. The internal
Operator CLI does not satisfy or replace this user-facing product scope.

### Config Editor

Technical authors maintain App Definitions, Recipes, Device Profiles, and
Device Plans as repository YAML, directly or through in-repository authoring
skills, and validate them with the Engine. The existing Config Editor is frozen
and retired from active supported use. Its source and authored data are
retained; feature work, bug fixes, compatibility maintenance, and API
adaptation are not part of Engine development.

### Qualification operator

An operator who records bounded evidence for approved targets through the same
Engine authority and the internal Operator CLI. The CLI supports scriptable
workflows, operator guidance, structured results, and meaningful errors; it
does not provide separate mutation authority or imply public distribution.

## Product Purpose

EmuChef proper is intended to make installation and configuration on supported
Android emulation handhelds approachable, portable, and reviewable through an
approved user-facing Client. Simulation is optional. Real execution is
controlled by exact target, strategy, and evidence, and remains disabled in
ordinary production pending explicit release authorization. The internal CLI
provides Engine workflow coverage and operator evidence; it is not a substitute
for the eventual GUI.

The end-user journey is **one guided setup** (UX-1 A), with additional reviews
when first-run defaults, new file bytes or OEM-script observations change the
trusted plan. Existing apps can be configured without reinstalling when safe.

## Positioning

App Definitions own intrinsic app facts and managed configuration rules;
Recipes define bounded workflows and exposed per-app settings; Device Profiles
and Plans determine capabilities and recommendations. Matching observed device
facts yields compatible Profiles, not necessarily a unique retail model:
competing non-generic matches require explicit session-bound user selection
before choosing a Device Plan. The trusted Rust Engine resolves authority,
files, and device actions. The internal Operator CLI calls the Engine in
process and supports operator guidance, scriptability, structured results, and
actionable errors. It is not a consumer-facing Client or an independently
approved distribution target. Reevaluate GUI scope after Engine completion;
any selected GUI must meet the retained end-user requirements.

Non-rooted devices with manufacturer-provided script runners may use a
**Device Profile-owned OEM execution strategy** with user-triggered privileged
scripts, ZIP outcome reports and alternating sequential ADB stages. The runner
never grants EmuChef direct ADB root. This is planned product behavior, not
present implementation or qualification.

## Operating Context

One Android device at a time. Android SDK Platform-Tools are user supplied;
EmuChef does not bundle, download, or silently acquire them. Host behavior is
qualified on the initial three native targets; exact release scope remains a
separate decision.
Users may select logical internal/SD Storage Targets and Setup Locations,
ROMs/BIOS, a generated app configuration or a reusable template, and reviewed
copy policies. Saved intent never stores reusable execution authority.

Under [ADR 0015](docs/adr/0015-verified-direct-copy-over-ordinary-adb.md), the planned ROM workflow will skip matching files
and verify each direct write by size and Android SHA-256. Space estimates
are advisory. Some files may succeed while others fail. An interrupted
overwrite can lose the original. EmuChef keeps no content backup.
This workflow awaits implementation and qualification.

A configuration file update preserves unrelated properties/comments where
supported and binds reviewed output and original state to the target. Per-file
original-byte backups are enabled by default, with per-file waivers after a
backup failure or an explicitly confirmed global opt-out. Restoration does not
imply whole-setup rollback.

## Capabilities and Constraints

- **Current implementation and accepted future requirements are distinct.**
  Runtime facts remain in `docs/architecture/` and original phase contracts.
  Product intent is normative in
  `docs/product/emuchef-requirements.md`; evidence obligations are tracked in
  `docs/product/qualification-obligations.md`.
- Mandatory review and immutable, scoped execution authority; simulation optional.
- The Rust Engine alone holds device, filesystem, planning, backup, update, and
  external-navigation authority. The Operator CLI calls it in process and does
  not retain reusable authority. Frozen graphical clients are not part of the
  target ownership model.
- Real execution feature-gated and default-off for production. No implicit
  privilege escalation, background auto-replay, whole-device rollback or
  credentialed update delivery without separate approval.
- On AYN, Retroid and AYANEO, OEM runner *feature eligibility* is Profile-based
  and not restricted by firmware/version allowlists or per-model rollout. Exact
  physical configuration/usability claims still require matching evidence.
- Device- and operation-bound results must distinguish verified success,
  partial/unverified results, blocked dependencies and independent cleanup
  warnings. Cleanup is required when artifacts are no longer needed but a
  failed cleanup alone is not a failed setup (Q81 C).

## Brand Commitments

The future GUI uses clear language for nontechnical users: app, device, storage choice, setup
and permissions rather than raw Recipe IDs, serials and runtime jargon.
Prefer truthful support information, explicit consent and actionable recovery
over unsupported automation.

## Device identification and qualification strategy

The KONKR Pocket Advance is an intended first-class full-setup product target, with a genuine Device Profile/Plan and operation-specific qualification required. Where ADB facts match multiple non-generic Profiles, selecting the intended Profile itself confirms it; saved intent, recommendations and reconnects cannot select one silently. Switching Profiles starts a fresh setup without cross-profile migration.

Direct ADB root is runtime authority; an OEM Root Script Runner is a separate Device Profile capability. Qualification-only trusted restriction of all privileged routes on a rooted test unit may exercise the same ordinary unprivileged Rust-planned workflow; it is never an end-user feature. Such evidence qualifies the tested unprivileged path only, not an actual OEM-assisted execution strategy or untested model-specific behavior. The reviewed plan retains immutable strategy, required operations and applicable gates.

## Evidence on Hand

The repository contains automated and historical physical evidence for
specific commits/workflows. It does **not** establish that the approved
configuration generator, OEM root-script path, corrected Mirror, broad
supported-device matrix or current EmuChef proper release is implemented or
physically qualified. Evidence contracts and outstanding repetitions are in
`docs/product/qualification-obligations.md`.

## Product Principles

1. A clear guided setup and exact review before mutation.
2. Portable, model-aware recommendations and trustworthy configuration composition.
3. One trusted runtime; no implicit file/device/frontend authority.
4. Verified outcomes, preserved recovery originals, bounded diagnostics and
   safe device cleanup.
5. Evidence before support or release claims; separate ownership for EmuChef
   proper, Config Editor and shared runtime.

## Accessibility & Inclusion

Keyboard-complete and screen-reader-operable flows, semantic landmarks,
accessible validation and progress, deterministic focus and safe fallback,
reduced motion, forced-colors, narrow-window and zoom resilience remain
requirements for any Client UI included in an explicitly approved scope. They do
not make either frozen graphical application an active product or release
target.
