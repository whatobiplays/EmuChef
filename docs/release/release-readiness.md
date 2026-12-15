At [ADR 0015](../adr/0015-verified-direct-copy-over-ordinary-adb.md) cutover, reconcile the native job list and helper map
with the actual build, its runners, authenticated evidence and admission
policy together. Only a genuinely helper-free candidate could use an
empty map. The existing checks below remain binding until then. No
production enablement or publication follows from a transfer result.

> **Release scope authority:** This document describes existing historical
> release evidence and continuing checks for the as-built GUI. The approved
> Engine architecture is in
> [ADR 0014](../adr/0014-rust-engine-and-operator-cli-ownership.md); product
> requirements and OEM/configuration obligations live in
> [EmuChef requirements](../product/emuchef-requirements.md); exact open
> obligations and source contracts are indexed by
> [qualification obligations](../product/qualification-obligations.md).
> Evidence recorded for prior Config Editor builds, ad-hoc EmuChef packages,
> or specific device workflows applies only to those recorded artifacts and
> targets. Both graphical applications are frozen and retired from active
> supported use. Current production `real-execution` remains default-off.
> The exact-build release gate evaluates obligations for a separately approved
> release scope; this document does not establish a release target or grant
> authorization.
>
# Release Readiness

## Available Evidence

- Rust backend format, check, tests, and clippy run locally.
- Frontend typechecking, logic tests, and production build run locally.
- Tauri shell format, check, tests, and clippy run locally.
- The [Phase 4A Python runtime retirement](../product/phase-4a-python-runtime-retirement.md)
  guard rejects Python product code, package metadata, runtime commands,
  sidecars, and backend selectors.
- Host-target sidecar preparation and bundle-input inspection are automated.
- A simulated packaged sidecar smoke exercises protocol behavior.
- Local HTTP/TLS tests and process-level CLI tests cover network artifact
  downloading, strict TLS, bounded redirects/timeouts, cache reuse, and cleanup.
- [Phase 5B APK verification and permission-automation evidence](evidence/phase-5b-apk-verification-2026-07-18.md)
  records the backend, Tauri, frontend, release-script-test, and repository
  integrity gates for commit
  `eb1f0d7c0a5d0c1f7c6e1ff9bbd4cde0ca2fa2d1`. It is automated
  documentation-release evidence only; it does not establish packaged,
  real-device, signed, notarized, clean-Mac, or public-release readiness.
- [Real-device RetroArch evidence](evidence/real-device-retroarch-2026-07-11.md)
  records the local baseline, HTTP(S) cold cache, warm cache, offline warm
  cache, matching cache manifests, and successful device provisioning on
  commit `5dca50603cf3a4831867c229157a94906151cbb7`.
- The production Tauri CSP is local-only, permits the two required IPC sources,
  and has negative regression coverage for disabled, wildcard, eval, inline,
  and broad-connect policies.
- [macOS signing and notarization evidence](evidence/macos-signing-notarization-2026-07-11.md)
  records completed Developer ID signing, hardened runtime, app and DMG
  notarization and stapling, and local Gatekeeper acceptance for commit
  `93f816fc1ea59cd034a40432e4e2a269e11eead7`.

## Publication protection status

| Stage | Status |
| --- | --- |
| Implementation | The canonical evaluator reports independent denial predicates, always denies publication, leaves the production security authority unconfigured, and has no publishing capability. Its synthetic policy mode exercises the same evaluator without retrieving or uploading candidate evidence. |
| Activation | Read-only inspection on 2026-11-30 verified active tag ruleset `28427619` and main branch ruleset `28427950`. The tag ruleset covers all tags and restricts creation, updates, and deletion with no bypass actors. The branch ruleset requires a pull request and the `Publication policy tests` check from GitHub Actions app `15368`; it requires no human approval and has no bypass actors. The repository had zero tags and zero Releases in that snapshot. |
| Hosted candidate evaluation | On integrated `main` at `e6a83ff7099f456f5dd5b3ef81100853a018b2e1`, read-only `candidate_evaluation` runs denied the frozen EmuChef GUI, frozen Config Editor, and an unqualified Engine. These runs used no qualification artifact and no release authorization. The results show evaluator denials; they are not publication attempts. See [hosted admission evidence](evidence/publication-admission-hosted-2026-11-30.md). |
| Fixture enforcement | The disposable fixture blocked a Release that needed a new tag and allowed a Release against an existing tag. This establishes the tag-rule limitation in the fixture only. No Release was attempted against EmuChef. See [fixture evidence](evidence/publication-freeze-fixture-2026-11-30.md). |

The active settings and repository-controlled route inventory are recorded in [publication-freeze-proposal.md](publication-freeze-proposal.md). The existing Engine feature-matrix workflow does not produce `publication-candidate.json`, and current authenticated run and job metadata do not establish Engine or Operator CLI qualification. A qualification producer and its evidence contract remain future work.

## Exact Engine release gate

No Engine or CLI release target is approved by the host qualification matrix.
The exact-build release gate must record the release scope, build identity, and
applicable evidence before any release claim. Native behavior qualification targets macOS
ARM64, Windows x86-64, and Linux x86-64; each target requires native behavioral
CI and representative host qualification. These requirements do not establish
GUI distribution or support on other architectures.

- Bind the complete Engine identity—source, dependencies, features, target,
  toolchain, and helpers—and the exact Operator CLI identity used for
  qualification. That record does not authorize CLI distribution. Keep run
  inputs separate from observed results.
- Require applicable Engine implementation and representative qualification,
  including emulator-side usability, the complete RetroArch journey, the
  mandatory second-format milestone, and full KONKR obligations. File-transfer
  success alone does not prove that the emulator can use the result.
- Keep production real execution default-off until separate owner/security
  authorization. Qualification eligibility does not grant production
  eligibility. Unresolved or uncertain mutation state blocks automatic retry.
- Require enforceable publication protection against frozen-client or
  unqualified artifacts before retiring or weakening existing GUI-related
  gates. Acceptance must demonstrate refusal to publish both a frozen-client
  artifact and an unqualified Engine candidate. Draft documentation PRs are not
  product releases.
- Keep publication disabled until the publication policy, its evidence bindings,
  and every release path meet this gate. Validate authenticated run and artifact
  timestamp chronology without applying a fixed age limit. Bind evidence to the
  repository, workflow, revision, exact run attempt, Engine and CLI identities,
  artifact digest, and release scope; reject an attempt superseded by a later
  attempt of the same run.
  Require exactly 17 successful jobs from one authenticated `push` attempt
  of the Engine feature matrix. These are `Backend behavior`, `Phase 6C.1 Android
  fixture contract`, `Execution feature policy` and all 14 native Engine lanes.
  Each name must occur once. Reject extra, missing, skipped or failed jobs.
  Bind the source run's head-repository ID
  to the repository and its head branch to the current default branch; a fork
  branch named `main` is not trusted. Candidate metadata cannot choose the
  workflow or reduce the check set. The
  feature-matrix workflow currently produces no `publication-candidate.json`,
  so its authenticated run/job metadata are available but candidate
  qualification artifacts and Engine/CLI identities are not. Synthetic policy
  fixtures test the evaluator and do not qualify a candidate. The
  [disposable tag-ruleset fixture](evidence/publication-freeze-fixture-2026-11-30.md)
  showed that the ruleset blocked a Release requiring a new tag but allowed one
  using an existing tag. Tag protection alone does not satisfy this requirement.
  Read-only settings inspection verified active tag ruleset `28427619` and
  branch ruleset `28427950`; the same snapshot had zero EmuChef tags and zero
  Releases. No Release was attempted against EmuChef, so publication
  enforcement on an actual EmuChef candidate remains unverified. No settings
  were changed during this acceptance work; see the current
  [ruleset and route inventory](publication-freeze-proposal.md).
- Before exact-release acceptance, enumerate each user-facing Client included
  in the candidate and bind its exact artifact identity to the supported host
  scope. The Operator CLI remains an internal development and qualification
  interface; its exact identity belongs in applicable evidence, but it is not
  the consumer Client and does not establish public CLI distribution. Reevaluate
  GUI scope after Engine completion. Apply graphical accessibility, privacy,
  packaging, signing, notarization, and clean-host requirements to a GUI only
  when its owner selects it for an exact release. Any excluded Client surface
  requires a contract-grounded scope decision; historical GUI evidence cannot
  qualify an Engine or CLI release.
- Keep Phase 4B production trust fail-closed until its separate trust
  configuration and exact-release evidence are approved.

## Separately Scoped and Deferred Releases

- **Graphical applications:** EmuChef and Config Editor remain frozen and retired from active supported use. Retain source and historical evidence. Do not perform compatibility maintenance, API adaptation, or packaging changes during Engine development.
- **GUI distribution:** The Apple Silicon Tauri package records an as-built target, not current release scope. Windows and Linux are initial Engine behavior hosts, not GUI packaging promises. Intel/universal macOS and other architectures remain deferred.
- **Additional Android models/firmware:** OEM runner feature eligibility for AYN/Retroid/AYANEO is Device Profile-based, not firmware-allowlisted or per-model rollout gated. Exact supported *workflow* claims still require applicable physical and emulator-usage evidence; unsupported targets and deferred product scopes do not become automatic release obligations.


Completed local signing and notarization for an older recorded commit do not
establish current-commit signing, clean-Mac packaged-GUI, or public-release
readiness. Signing, notarization, and artifact verification must be repeated for
each release.

Phase 4B signed discovery and manual browser handoff are implemented but
fail-closed in production because trust remains unconfigured. This is not an
in-place updater: EmuChef never downloads or verifies the local browser DMG,
installs an app, or restarts itself.
