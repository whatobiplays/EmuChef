# ADR 0014: Rust Engine and Operator CLI ownership

**Status:** Accepted target architecture; implementation and qualification remain outstanding.

**Authority:** Owner-approved architecture decision. This record defines the target system and carries forward the approved safety refinements and engineering defaults. Existing Tauri, React, sidecar, and CLI behavior remains as-built until separately changed and qualified.

**Scoped supersession.** [ADR 0015](0015-verified-direct-copy-over-ordinary-adb.md) governs ordinary ADB content.
Use the reviewed serial alone for selection and check observed transport
drift. No custom server or helper is required. Hold account exclusion
through all local mutating activity, including children surviving abrupt
owner loss. Once it ends, require exclusive use and fresh review.
Report observed effects, including partial or unknown results. A crash
can prevent reporting. After reviewed one-time disposition, retain no
ROM recovery compatibility path.

## Context

The current repository contains a Rust backend used by CLI commands and Tauri sidecars. The two graphical applications are frozen and retired from active supported use. Maintaining their lifecycle and compatibility contracts would keep multiple clients in the authority path and make safe Engine replacement harder to establish.

The product needs one reusable Rust Engine that can own setup planning, review, admission, execution, recovery, and qualification evidence. A local Operator CLI can call that Engine in process and present the operator-facing workflow without creating another authority layer.

## Decision

### Engine and client ownership

The Rust Engine is the single authority for discovery, current-session Device Profile selection, capability and strategy decisions, storage resolution, setup intent, planning, review, consent, admission, execution, cancellation, reporting, and recovery. The internal Operator CLI calls the Engine in process. It handles command intent, operator guidance, scriptable workflow coverage, operating-system signals, progress presentation, structured results, meaningful errors, and evidence export; it does not retain executable authority or duplicate the Engine lifecycle. It is a development and qualification interface, not a consumer product or an independently approved distribution target.

One ordinary run is one Engine invocation. A run may contain multiple reviews when later effects depend on observations made during the run. There is no required daemon, IPC service, generic workflow engine, parallel CLI lifecycle, or compatibility-only migration of duplicated qualification controllers.

The CLI supports bounded inspection of outstanding operations and evidence-based reconciliation through ordinary Engine authority. It cannot force-clear unresolved state or bypass review. Any future GUI remains subject to owner reevaluation after Engine completion and retains the accepted end-user requirements.

### Review, consent, and mutation admission

The Engine constructs and retains the exact operation that requires a decision. The client obtains the operator's decision and returns it to the Engine. The Engine verifies that the decision still applies to current authority, consumes it once, and dispatches the retained operation. Where a bounded programmatic approval is used, it checks the actual Engine-generated review against the authorized device, Profile, strategy, capability, source, destination, effect, preparation, and cleanup bounds. A caller-supplied summary or weaker projection cannot authorize the operation. There is no global unrestricted “yes,” caller-supplied executable plan, or separate privilege grant. Consent never substitutes for ordinary admission.

Every reachable mutating route follows this boundary, including configuration writes, backup-failure waivers, app launch, repair, and cleanup. Before enabling a supported mutating Engine workflow, the legacy runtime cutover must retire or make unavailable competing apply/start paths and reconcile existing safety fences. A stale review, unresolved operation, or mismatched identity blocks mutation. Arbitrary old binaries and uncooperative writers are outside the supported threat model.

### Durable state, exclusion, and restart

Persisted state records progress, evidence, and recovery facts. It never restores reusable execution authority after restart. Durable user state is independent of build directories and checkouts. A conservative per-user, host-wide mutation lock serializes mutating runs initially; exclusion and unresolved-operation uncertainty are separate conditions.

All routes check applicable obligations. Only ordinary Verified Direct Copy is exempt from creating a durable operation record.

Immediately before admission, while holding mutation exclusion, the Engine inspects outstanding durable execution and recovery obligations and revalidates the reviewed operation. Durable-state inspection and review revalidation are separate checks: fresh review inputs do not prove that no earlier operation remains unresolved. If invocation A is reviewed, invocation B establishes an unresolved obligation, and A then acquires the lock, A must observe B's obligation and refuse admission. For every other mutating route, persist and sync a durable pre-dispatch operation record before any potentially mutating dispatch; persistence failure prevents dispatch. Startup inspection remains useful for recovery but does not replace this admission-time check. For those other routes, if remote quiescence is unproven, block new writes and require evidence-based reconciliation followed by fresh review before repair or retry. Unknown, corrupt, or unsupported state blocks; there is no force-clear path. Use minimal durable filesystem state; do not add a database, general policy engine, or generic recovery framework without demonstrated need.

### Hosts, ADB, and path boundaries

Initial native behavior targets are macOS ARM64, Windows x86-64, and Linux x86-64. Native behavioral CI covers all three. Intel/universal macOS, other architectures, and GUI distribution are deferred. Host qualification does not by itself establish a supported release or production execution.

Platform-Tools remain user-provided. An explicit ADB path is authoritative and fails if invalid; otherwise resolve from `PATH`, then report an actionable error. Validate and bind executable identity and use a controlled transport policy. Do not automatically acquire Platform-Tools or accept their licenses. ADB server use is shared and follows a controlled endpoint policy; never issue blanket `kill-server` or infer remote quiescence from host-process exit.

Keep host paths, Android paths, and portable relative template paths as separate domains. Reject unsupported mappings and traversal rather than redirecting them. Spaces are valid in otherwise safe relative template paths. Where used, verify embedded Android helper artifacts and bind their identities into the Engine candidate. Helper producer toolchains are build-time requirements; they are distinct from runtime prerequisites.

### Operation lifecycle and truthful outcomes

The Engine owns cancellation, shutdown, abrupt owner loss, settlement of owned activity, and uncertainty. The CLI forwards signals and presents bounded progress and a retrievable terminal result. Only for ordinary content, a crash before reporting can leave no result. Never invent one on restart. Do not invoke callbacks while admission or transition locks are held. Failure to persist mandatory safety state prevents dispatch or leaves the operation unresolved and blocks later writes. Failure to export qualification evidence marks that qualification result incomplete; it does not rewrite an established device outcome. Local cleanup does not erase uncertainty about remote work.

Outside ordinary Verified Direct Copy, stop when a mutation's outcome is uncertain or remote quiescence is unproven. Do not retry automatically. Reconciliation must use evidence, and repair or retry requires a fresh review. Reports distinguish verified success, partial or unverified effects, blocked work, and independent cleanup warnings. Preserve existing Add or Update Copy, Replace Destination Copy, and Mirror Copy semantics. “ROM Merge” means Add or Update Copy; it does not mean Mirror Copy. Keep broad, freshly reviewed per-file restoration under its existing recovery contract; a narrow configuration-write path does not replace it or imply whole-setup rollback.

### Qualification, production eligibility, and identity

Use outcome-based unit and integration tests, failure injection, real CLI end-to-end tests, and native host behavior tests. Native tests cover process lifecycle, filesystem behavior, locks, durable state, path confinement, and, where used, verified Android helper artifacts and paths. Prefer automated evidence; use manual steps only where reliable automation is unavailable and record why. Physical qualification is separate, scoped, and explicitly authorized. A bounded candidate may be eligible for qualification through ordinary Engine admission without promoting any production capability. Representative development qualification and exact-release acceptance remain distinct. Record NOT RUN distinctly from a pass. Qualification eligibility does not grant production eligibility; real production execution remains default-off pending separate release authorization.

Record identity for the whole Engine implementation, including source, dependencies, features, target, toolchain, and helpers, and for the exact CLI. Keep run inputs and observed results separate. GUI-only material is not part of Engine identity.

### Compatibility and retained data

Pre-v1 command, API, schema, and protocol compatibility is not promised. The frozen graphical applications receive no feature work, bug fixes, compatibility maintenance, or API adaptation; retain their source for later reconsideration. Engine development may break their builds.

Preserve user-authored setups, templates, definitions, recovery originals, historical evidence, and unresolved safety state. Reject incompatible or unreadable data without silent loss. Do not create a permanent migration framework. Release restrictions must prevent publishing frozen or unqualified artifacts before any existing GUI-related gate is retired or weakened.

#### Existing test and release-gate disposition

The existing workflows exercise both transferable product behavior and retired client surfaces. Their target disposition is:

| Existing check or evidence | Target disposition | Successor owner |
| --- | --- | --- |
| Rust planning, execution admission, copy, recovery, process, path, and Android-helper behavior in `emuchef-execution-feature-matrix.yml` and the backend test suite | Move coverage of the safety obligations that remain under ADR 0015 to native Engine builds and tests. Retain recovery and helper coverage only where the candidate still requires it. Obsolete ordinary-ROM tests need not remain executable. Keep any mutation unavailable until replacement coverage passes. | Native Engine foundation and vertical behavior slices. |
| Phase 6C/6D.6 fixture contracts, validators, source records, and exact-build device evidence | Preserve historical source records and exact-build evidence. Retain or replace validator coverage for obligations that still apply under ADR 0015 to the exact Engine candidate and target. Obsolete validators need not remain executable. Historical passes do not qualify changed behavior. | Engine qualification and exact-release assessment. |
| React interaction, Tauri package, Config Editor sidecar, GUI accessibility, normalized package, signing, notarization, and packaged-host checks in `emuchef-execution-feature-matrix.yml` and `emuchef-macos-qualification.yml` | Pause GUI-based qualification and defer client-specific acceptance and package evidence. Retain the full requirements for owner reevaluation after Engine completion; do not make them an Engine completion prerequisite. | G — deferred GUI reevaluation and applicable Client acceptance; #66 — exact-release assessment. |
| Assertions that exist only to preserve retired GUI transport, sidecar protocol, or pre-v1 API/schema compatibility | Retire after the publication barrier is active and equivalent Engine admission and safety coverage is protected. If replacement coverage is absent, keep the affected mutation unavailable. | Publication protection and native Engine behavior coverage. |

Do not remove or weaken a current branch, CI, or release gate before publication protection is enforceable. This decision classifies the existing gates; successor work implements the protection and transfers. The [release-readiness contract](../release/release-readiness.md) records exact release scope and evidence.

## Rationale and rejected alternatives

One in-process Engine keeps authority, mutation admission, and recovery in one place while allowing a simple operator surface. A daemon or required IPC protocol would add lifecycle and transport failure modes without serving the initial host workflow. Keeping GUI clients active would preserve a second lifecycle and compatibility burden. Reconstructing qualification state from frontend events would weaken the connection between observed effects and durable evidence.

## Relationship to earlier ADRs

ADR 0001 remains an as-built record for the frozen Config Editor and sidecar; ADR 0014 supersedes its ownership decision for future product work. ADR 0002 describes current CLI output behavior, not a pre-v1 compatibility promise. ADR 0003's Rust ownership of device observations is retained under the Engine. ADR 0004's single authoritative qualification observer remains valid; its Tauri orchestration is as-built and must not become a second target lifecycle.

ADRs 0005, 0006, and 0009 retain their domain ownership decisions. ADRs 0007, 0008, and 0010–0013 retain storage, copy, recovery, OEM, configuration-write, and Profile-selection semantics; the Engine becomes their target runtime owner. The narrow configuration-write scope does not replace broad per-file restoration or authorize whole-setup rollback.

## Consequences

This is a target contract, not a claim about current code. Documentation and successor tasks must distinguish the target from the existing Tauri/React/sidecar implementation. The old clients remain frozen until an owner revisits them. Engine work must establish legacy cutover, durable-state reconciliation, native host behavior, and exact-release evidence before claiming supported mutation or publication. Engine completion does not approve public CLI distribution; GUI and release scope remain separate owner decisions.
